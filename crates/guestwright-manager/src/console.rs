//! The VM console: renders the guest's serial terminal and turns key
//! presses into bytes for it.

use eframe::egui::{
    self, text::LayoutJob, Color32, Event, EventFilter, FontId, Key, Modifiers, Sense, Stroke,
    TextFormat,
};

const BG: Color32 = Color32::from_rgb(12, 12, 14);
const FG: Color32 = Color32::from_rgb(204, 204, 204);

/// Standard xterm 16-colour palette.
const PALETTE: [Color32; 16] = [
    Color32::from_rgb(0, 0, 0),
    Color32::from_rgb(205, 49, 49),
    Color32::from_rgb(13, 188, 121),
    Color32::from_rgb(229, 229, 16),
    Color32::from_rgb(36, 114, 200),
    Color32::from_rgb(188, 63, 188),
    Color32::from_rgb(17, 168, 205),
    Color32::from_rgb(229, 229, 229),
    Color32::from_rgb(102, 102, 102),
    Color32::from_rgb(241, 76, 76),
    Color32::from_rgb(35, 209, 139),
    Color32::from_rgb(245, 245, 67),
    Color32::from_rgb(59, 142, 234),
    Color32::from_rgb(214, 112, 214),
    Color32::from_rgb(41, 184, 219),
    Color32::from_rgb(255, 255, 255),
];

pub fn colour(c: vt100::Color, default: Color32, bold: bool) -> Color32 {
    match c {
        vt100::Color::Default => default,
        vt100::Color::Idx(i) if i < 8 && bold => PALETTE[i as usize + 8],
        vt100::Color::Idx(i) if i < 16 => PALETTE[i as usize],
        vt100::Color::Idx(i) if i >= 232 => {
            let v = 8 + (i - 232) * 10;
            Color32::from_rgb(v, v, v)
        }
        vt100::Color::Idx(i) => {
            let i = i - 16;
            let s = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            Color32::from_rgb(s(i / 36), s((i / 6) % 6), s(i % 6))
        }
        vt100::Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
    }
}

/// Map an egui key event to terminal bytes.
pub fn key_bytes(key: Key, mods: Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    let csi = |s: &str| Some(format!("\x1b[{s}").into_bytes());
    let cur = |c: char| {
        if app_cursor {
            Some(format!("\x1bO{c}").into_bytes())
        } else {
            Some(format!("\x1b[{c}").into_bytes())
        }
    };
    if mods.ctrl && !mods.alt {
        let name = key.name();
        if name.len() == 1 {
            let c = name.as_bytes()[0].to_ascii_lowercase();
            if c.is_ascii_lowercase() {
                return Some(vec![c & 0x1f]);
            }
        }
    }
    match key {
        Key::Enter => Some(b"\r".to_vec()),
        Key::Backspace => Some(vec![0x7f]),
        Key::Tab if mods.shift => csi("Z"),
        Key::Tab => Some(b"\t".to_vec()),
        Key::Escape => Some(vec![0x1b]),
        Key::ArrowUp => cur('A'),
        Key::ArrowDown => cur('B'),
        Key::ArrowRight => cur('C'),
        Key::ArrowLeft => cur('D'),
        Key::Home => cur('H'),
        Key::End => cur('F'),
        Key::Insert => csi("2~"),
        Key::Delete => csi("3~"),
        Key::PageUp => csi("5~"),
        Key::PageDown => csi("6~"),
        Key::F1 => Some(b"\x1bOP".to_vec()),
        Key::F2 => Some(b"\x1bOQ".to_vec()),
        Key::F3 => Some(b"\x1bOR".to_vec()),
        Key::F4 => Some(b"\x1bOS".to_vec()),
        _ => None,
    }
}

/// Draw the console. Returns the bytes typed (if focused) and where it was drawn.
pub fn show(ui: &mut egui::Ui, parser: &mut vt100::Parser, live: bool) -> (Vec<u8>, egui::Rect) {
    let (rows, cols) = parser.screen().size();
    let (rows, cols) = (rows.get(), cols.get());
    // Scale the font so the whole terminal fits the space available, like a
    // VM connection window's "zoom to fit".
    let probe = FontId::monospace(10.0);
    let (w10, h10) = ui.fonts_mut(|f| (f.glyph_width(&probe, 'M'), f.row_height(&probe)));
    let avail = ui.available_size() - egui::vec2(16.0, 16.0);
    let pt = (10.0 * (avail.x / (w10 * cols as f32)).min(avail.y / (h10 * rows as f32))).clamp(7.0, 18.0);
    let font = FontId::monospace(pt.floor());
    let (char_w, row_h) = ui.fonts_mut(|f| (f.glyph_width(&font, 'M'), f.row_height(&font)));
    let size = egui::vec2(char_w * cols as f32 + 16.0, row_h * rows as f32 + 16.0);

    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let id = response.id;
    if response.clicked() {
        response.request_focus();
    }
    let focused = response.has_focus();
    if focused {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                id,
                EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true },
            )
        });
    }

    // Scroll back through history with the wheel.
    if response.hovered() {
        let dy = ui.input(|i| i.smooth_scroll_delta.y);
        if dy != 0.0 {
            let screen = parser.screen_mut();
            let lines = (dy / row_h).round() as isize;
            let target = (screen.scrollback() as isize + lines).max(0) as usize;
            screen.set_scrollback(target);
        }
    }

    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, BG);
    let origin = rect.min + egui::vec2(8.0, 8.0);
    let screen = parser.screen();

    for r in 0..rows {
        let mut job = LayoutJob::default();
        for c in 0..cols {
            let Some(cell) = screen.cell(r, c) else { continue };
            if cell.is_wide_continuation() {
                continue;
            }
            let mut fg = colour(cell.fgcolor(), FG, cell.bold());
            let mut bg = colour(cell.bgcolor(), Color32::TRANSPARENT, false);
            if cell.inverse() {
                std::mem::swap(&mut fg, &mut bg);
                if fg == Color32::TRANSPARENT {
                    fg = BG;
                }
                if bg == Color32::TRANSPARENT {
                    bg = FG;
                }
            }
            let text = if cell.has_contents() { cell.contents() } else { " " };
            job.append(
                text,
                0.0,
                TextFormat {
                    font_id: font.clone(),
                    color: fg,
                    background: bg,
                    underline: if cell.underline() { Stroke::new(1.0, fg) } else { Stroke::NONE },
                    ..Default::default()
                },
            );
        }
        let galley = ui.fonts_mut(|f| f.layout_job(job));
        painter.galley(origin + egui::vec2(0.0, r as f32 * row_h), galley, FG);
    }

    // Cursor.
    if live && screen.scrollback() == 0 && !screen.hide_cursor() {
        let (cr, cc) = screen.cursor_position();
        let p = origin + egui::vec2(cc as f32 * char_w, cr as f32 * row_h);
        let cursor = egui::Rect::from_min_size(p, egui::vec2(char_w, row_h));
        if focused {
            painter.rect_filled(cursor, 0.0, FG.gamma_multiply(0.7));
        } else {
            painter.rect_stroke(cursor, 0.0, Stroke::new(1.0, FG), egui::StrokeKind::Inside);
        }
    }
    if focused {
        painter.rect_stroke(rect, 4.0, Stroke::new(1.5, ui.visuals().selection.stroke.color), egui::StrokeKind::Inside);
    }

    // Keyboard.
    let mut out = Vec::new();
    if focused && live {
        let app_cursor = screen.application_cursor();
        ui.input(|i| {
            for e in &i.events {
                match e {
                    Event::Text(t) => out.extend_from_slice(t.as_bytes()),
                    // Pasting from the host clipboard types it into the guest.
                    Event::Paste(t) => out.extend_from_slice(t.replace("\r\n", "\n").replace('\n', "\r").as_bytes()),
                    // Ctrl-C/Ctrl-X reach the guest as control characters, like a terminal.
                    Event::Copy => out.push(0x03),
                    Event::Cut => out.push(0x18),
                    Event::Key { key, pressed: true, modifiers, .. } => {
                        if let Some(b) = key_bytes(*key, *modifiers, app_cursor) {
                            out.extend(b);
                        }
                    }
                    _ => {}
                }
            }
        });
        if !out.is_empty() {
            // Typing snaps back to the live screen.
            parser.screen_mut().set_scrollback(0);
        }
    }
    (out, rect)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_map_to_terminal_sequences() {
        let none = Modifiers::NONE;
        assert_eq!(key_bytes(Key::Enter, none, false), Some(b"\r".to_vec()));
        assert_eq!(key_bytes(Key::ArrowUp, none, false), Some(b"\x1b[A".to_vec()));
        assert_eq!(key_bytes(Key::ArrowUp, none, true), Some(b"\x1bOA".to_vec()));
        assert_eq!(key_bytes(Key::C, Modifiers::CTRL, false), Some(vec![3]));
        assert_eq!(key_bytes(Key::D, Modifiers::CTRL, false), Some(vec![4]));
        assert_eq!(key_bytes(Key::Delete, none, false), Some(b"\x1b[3~".to_vec()));
        assert_eq!(key_bytes(Key::A, none, false), None, "letters arrive as Text events");
    }

    #[test]
    fn palette_mapping() {
        assert_eq!(colour(vt100::Color::Default, FG, false), FG);
        assert_eq!(colour(vt100::Color::Idx(1), FG, false), PALETTE[1]);
        assert_eq!(colour(vt100::Color::Idx(1), FG, true), PALETTE[9], "bold brightens");
        assert_eq!(colour(vt100::Color::Idx(16), FG, false), Color32::from_rgb(0, 0, 0));
        assert_eq!(colour(vt100::Color::Idx(231), FG, false), Color32::from_rgb(255, 255, 255));
        assert_eq!(colour(vt100::Color::Rgb(1, 2, 3), FG, false), Color32::from_rgb(1, 2, 3));
    }
}
