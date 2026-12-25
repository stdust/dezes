use ratatui::{
    Frame,
    prelude::*,
    widgets::{Clear, Paragraph},
};

use crate::{
    app::App,
    editor::{AppView, UIState},
    global, header,
    hex::{self, comment},
    ruler, text,
};

/// This is the main drawing/rendering function that
/// draws the layout areas and renders all Ratatui
/// widgets by calling the right functions to do so.
/// It is passed as callback function to terminal.draw()
/// in the main() loop.
fn split_content_and_scrollbar(middle_area: Rect, show_scrollbar: bool) -> (Rect, Rect) {
    if show_scrollbar && middle_area.width >= 4 {
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(vec![Constraint::Min(0), Constraint::Length(2)])
            .split(middle_area);
        (split[0], split[1])
    } else {
        (middle_area, Rect::default())
    }
}

pub fn draw(frame: &mut Frame, app: &mut App) {
    if frame.area().width < 68 || frame.area().height < 10 {
        let err = Paragraph::new("dezes needs at least a 68x10 terminal.");
        frame.render_widget(err, frame.area());
        return;
    }

    // The easter egg owns the whole screen: no ruler, no status bar, no theme.
    if app.state == UIState::Matrix {
        global::matrix::draw(app, frame);
        return;
    }

    // Fill entire terminal background with theme's main background color
    let bg_fill = Paragraph::new("").style(app.config.theme.main);
    frame.render_widget(bg_fill, frame.area());

    // Draw things depending on the view
    match app.editor_view {
        AppView::Hex => {
            let constraints = vec![
                Constraint::Length(1),       // ruler
                Constraint::Percentage(100), // middle area (hex content)
                Constraint::Length(1),       // status bar
                Constraint::Length(1),       // command bar
            ];

            let vertical_layout = Layout::default()
                .direction(Direction::Vertical)
                .constraints(constraints)
                .split(frame.area());

            // Draw ruler at the top
            ruler::ruler_draw(app, frame, vertical_layout[0]);

            // Draw status bar at the bottom
            global::status_bar::status_bar_draw(app, frame, vertical_layout[2]);

            app.command_area = vertical_layout[3];

            let (content_area, scrollbar_area) =
                split_content_and_scrollbar(vertical_layout[1], app.config.scrollbar);
            app.scrollbar_area = scrollbar_area;

            let addr_col_width = app.get_addr_col_width() as u16;
            // `max(1)` + `saturating_sub`: `:set byteline 0` used to make this
            // `0 * 3 - 1` and panic on the next frame.
            let bpl = (app.config.hex_mode_bytes_per_line.max(1) as u16).min(u16::MAX / 3);
            let hex_width = (bpl * 3).saturating_sub(1);

            let enc1_name_len = (app.text_view.table.name().len() + 2) as u16;
            let enc1_width = bpl.max(enc1_name_len);

            if let Some(enc2_table) = app.hex_view.enc2_table {
                let enc2_name_len = (enc2_table.name().len() + 2) as u16;
                let enc2_width = bpl.max(enc2_name_len);

                let horizontal_layout = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints(vec![
                        Constraint::Length(addr_col_width),
                        Constraint::Length(1), // vertical separator 1
                        Constraint::Length(hex_width),
                        Constraint::Length(1), // vertical separator 2
                        Constraint::Length(enc1_width),
                        Constraint::Length(1), // vertical separator 3
                        Constraint::Length(enc2_width),
                        Constraint::Length(1), // vertical separator 4 (right of enc2)
                        Constraint::Min(0),    // remaining space
                    ])
                    .split(content_area);

                let sep_height = horizontal_layout[0].height as usize;
                let bg_color = app.config.theme.main.bg.unwrap_or(Color::Reset);
                let sep_fg = app.config.theme.dimmed.fg.unwrap_or(Color::DarkGray);
                let sep_style = Style::default().fg(sep_fg).bg(bg_color);
                // Built once and borrowed by all four separators, instead of
                // cloning the String three extra times every frame.
                let sep_str = "│\n".repeat(sep_height);
                let sep_para1 = Paragraph::new(sep_str.as_str()).style(sep_style);
                let sep_para2 = Paragraph::new(sep_str.as_str()).style(sep_style);
                let sep_para3 = Paragraph::new(sep_str.as_str()).style(sep_style);
                let sep_para4 = Paragraph::new(sep_str.as_str()).style(sep_style);

                hex::draw::draw_hex_offsets(app, frame, horizontal_layout[0]);
                frame.render_widget(sep_para1, horizontal_layout[1]);
                hex::draw::draw_hex_contents(app, frame, horizontal_layout[2]);
                frame.render_widget(sep_para2, horizontal_layout[3]);
                hex::draw::draw_hex_ascii(app, frame, horizontal_layout[4], false);
                frame.render_widget(sep_para3, horizontal_layout[5]);
                hex::draw::draw_hex_ascii(app, frame, horizontal_layout[6], true);
                frame.render_widget(sep_para4, horizontal_layout[7]);
            } else {
                let horizontal_layout = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints(vec![
                        Constraint::Length(addr_col_width),
                        Constraint::Length(1), // vertical separator 1
                        Constraint::Length(hex_width),
                        Constraint::Length(1), // vertical separator 2
                        Constraint::Length(enc1_width),
                        Constraint::Length(1), // vertical separator 3 (right of enc1)
                        Constraint::Min(0),    // remaining space
                    ])
                    .split(content_area);

                let sep_height = horizontal_layout[0].height as usize;
                let bg_color = app.config.theme.main.bg.unwrap_or(Color::Reset);
                let sep_fg = app.config.theme.dimmed.fg.unwrap_or(Color::DarkGray);
                let sep_style = Style::default().fg(sep_fg).bg(bg_color);
                let sep_str = "│\n".repeat(sep_height);
                let sep_para1 = Paragraph::new(sep_str.as_str()).style(sep_style);
                let sep_para2 = Paragraph::new(sep_str.as_str()).style(sep_style);
                let sep_para3 = Paragraph::new(sep_str.as_str()).style(sep_style);

                hex::draw::draw_hex_offsets(app, frame, horizontal_layout[0]);
                frame.render_widget(sep_para1, horizontal_layout[1]);
                hex::draw::draw_hex_contents(app, frame, horizontal_layout[2]);
                frame.render_widget(sep_para2, horizontal_layout[3]);
                hex::draw::draw_hex_ascii(app, frame, horizontal_layout[4], false);
                frame.render_widget(sep_para3, horizontal_layout[5]);
            }
            comment::comment_show_draw(app, frame);
            if app.config.scrollbar {
                crate::scrollbar::draw_scrollbar(app, frame, scrollbar_area);
            }
        }
        AppView::Text => {
            let constraints = vec![
                Constraint::Percentage(100), // middle area (text content)
                Constraint::Length(1),       // status bar
                Constraint::Length(1),       // command bar
            ];

            let vertical_layout = Layout::default()
                .direction(Direction::Vertical)
                .constraints(constraints)
                .split(frame.area());

            // Draw status bar at the bottom
            global::status_bar::status_bar_draw(app, frame, vertical_layout[1]);

            app.command_area = vertical_layout[2];

            let (content_area, scrollbar_area) =
                split_content_and_scrollbar(vertical_layout[0], app.config.scrollbar);
            app.scrollbar_area = scrollbar_area;

            let horizontal_layout = Layout::default()
                .direction(Direction::Horizontal)
                .constraints(vec![Constraint::Percentage(100)])
                .split(content_area);

            text::draw::text_contents_draw(app, frame, horizontal_layout[0]);
            app.text_view.area_height = horizontal_layout[0].height;

            if app.config.scrollbar {
                crate::scrollbar::draw_scrollbar(app, frame, scrollbar_area);
            }
        }
        AppView::Header => {
            let constraints = vec![
                Constraint::Percentage(100), // middle area (text content)
                Constraint::Length(1),       // status bar
                Constraint::Length(1),       // command bar
            ];

            let vertical_layout = Layout::default()
                .direction(Direction::Vertical)
                .constraints(constraints)
                .split(frame.area());

            // Draw status bar at the bottom
            global::status_bar::status_bar_draw(app, frame, vertical_layout[1]);

            app.command_area = vertical_layout[2];

            let (content_area, scrollbar_area) =
                split_content_and_scrollbar(vertical_layout[0], app.config.scrollbar);
            app.scrollbar_area = scrollbar_area;

            let horizontal_layout = Layout::default()
                .direction(Direction::Horizontal)
                .constraints(vec![Constraint::Percentage(100)])
                .split(content_area);

            header::draw::header_contents_draw(app, frame, horizontal_layout[0]);

            if app.config.scrollbar {
                crate::scrollbar::draw_scrollbar(app, frame, scrollbar_area);
            }
        }
        AppView::Disasm => {
            let constraints = vec![
                Constraint::Length(1),       // ruler header
                Constraint::Min(0),          // middle area (disasm content)
                Constraint::Length(1),       // status bar
                Constraint::Length(1),       // command bar
            ];

            let vertical_layout = Layout::default()
                .direction(Direction::Vertical)
                .constraints(constraints)
                .split(frame.area());

            ruler::ruler_draw(app, frame, vertical_layout[0]);

            // Draw status bar at the bottom
            global::status_bar::status_bar_draw(app, frame, vertical_layout[2]);

            app.command_area = vertical_layout[3];

            let (content_area, scrollbar_area) =
                split_content_and_scrollbar(vertical_layout[1], app.config.scrollbar);
            app.scrollbar_area = scrollbar_area;

            let horizontal_layout = Layout::default()
                .direction(Direction::Horizontal)
                .constraints(vec![Constraint::Percentage(100)])
                .split(content_area);

            crate::disasm::draw::draw_disasm_view(app, frame, horizontal_layout[0]);

            if app.config.scrollbar {
                crate::scrollbar::draw_scrollbar(app, frame, scrollbar_area);
            }
        }
        AppView::Diff => {
            let constraints = vec![
                Constraint::Percentage(100), // split top/bottom diff panes
                Constraint::Length(1),       // status bar
                Constraint::Length(1),       // command / hint bar
            ];

            let vertical_layout = Layout::default()
                .direction(Direction::Vertical)
                .constraints(constraints)
                .split(frame.area());

            app.scrollbar_area = Rect::default();
            crate::diff::draw::draw_diff_view(app, frame, vertical_layout[0]);
            global::status_bar::status_bar_draw(app, frame, vertical_layout[1]);
            app.command_area = vertical_layout[2];
            comment::comment_show_draw(app, frame);
        }
    }

    // The right event handler function is set by the keypress
    // for example, in hex/events.rs, F5 (Goto) will set app.dialog_renderer
    // to Some(global::goto::draw_hex_dialog_goto). The code below just executes
    // the function pointed by this field if there's any.
    if app.state == UIState::DialogReplacePattern {
        crate::hex::replace_dialog::draw_replace_dialog(app, frame, frame.area());
    } else if app.state == UIState::DialogHeaderEdit {
        header::edit_dialog::draw_header_edit_dialog(app, frame);
    } else if let Some(f) = app.dialog_renderer {
        f(app, frame);
    }

    if let Some(f) = app.dialog_2nd_renderer {
        f(app, frame);
    }

    // Refusal messages (read-only shortcuts, failed saves) own the command bar
    // until the next key press. Drawn last so it also covers a stale
    // `dialog_renderer` that renders into the same one-line area.
    if let Some(message) = app.status_error.clone() {
        render_status_line(
            frame,
            app.command_area,
            &message,
            app.config.theme.error,
            app.config.theme.highlight,
            app.status_bar_selection,
        );
    } else if let Some(message) = app.status_info.clone() {
        render_status_line(
            frame,
            app.command_area,
            &message,
            app.config.theme.main,
            app.config.theme.highlight,
            app.status_bar_selection,
        );
    } else if global::hint_bar::should_show(app) {
        // Last claim on the command-bar row: the command line, dialogs and messages
        // all get it first. See `global/hint_bar.rs`.
        let area = app.command_area;
        global::hint_bar::hint_bar_draw(app, frame, area);
    }
}

fn render_status_line(
    frame: &mut Frame,
    area: Rect,
    message: &str,
    base_style: Style,
    highlight_style: Style,
    selection: Option<(u16, u16)>,
) {
    frame.render_widget(Clear, area);
    if let Some((start, end)) = selection {
        let min_c = start.min(end) as usize;
        let max_c = start.max(end) as usize;
        let chars: Vec<char> = message.chars().collect();
        if min_c < max_c && min_c < chars.len() {
            let p1_end = min_c;
            let p2_end = max_c.min(chars.len());
            let mut spans = Vec::new();
            if p1_end > 0 {
                let s1: String = chars[..p1_end].iter().collect();
                spans.push(Span::styled(s1, base_style));
            }
            let s2: String = chars[p1_end..p2_end].iter().collect();
            spans.push(Span::styled(s2, highlight_style));
            if p2_end < chars.len() {
                let s3: String = chars[p2_end..].iter().collect();
                spans.push(Span::styled(s3, base_style));
            }
            let para = Paragraph::new(Line::from(spans)).style(base_style);
            frame.render_widget(para, area);
            return;
        }
    }
    let para = Paragraph::new(message).style(base_style);
    frame.render_widget(para, area);
}
