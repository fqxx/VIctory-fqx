//! The in-game Lua panel: Dear ImGui, drawn here in software into an RGBA
//! picture that the host copies onto the frame (as its F1 menu does), so
//! nothing of the host's renderer changes. The host hands the input it took
//! while the panel was open (`UiIn`) and gets the picture back (`UiOut`).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use imgui::{
    Condition, Context, DrawCmd, DrawCmdParams, DrawData, DrawVert, FontConfig, FontSource, Key, MouseButton,
    StyleColor, TextureId, WindowFlags,
};

/// One input event the host's window received while the panel was open.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct UiEvent {
    /// 0: a character (UTF-16 unit in `code`), 1: key down, 2: key up
    /// (virtual-key code in `code`).
    pub kind: u32,
    pub code: u32,
}

/// What the host hands each frame while the panel is shown.
#[repr(C)]
pub struct UiIn {
    /// The frame's size in pixels.
    pub width: u32,
    pub height: u32,
    /// The cursor in frame pixels.
    pub mouse_x: f32,
    pub mouse_y: f32,
    /// Bit 0 left, 1 right, 2 middle.
    pub buttons: u32,
    /// Wheel notches since the last frame (up positive).
    pub wheel: f32,
    /// Seconds since the last frame.
    pub dt: f32,
    pub nevents: u32,
    pub events: *const UiEvent,
}

/// The picture to copy onto the frame: RGBA8, opaque, `stride` bytes a row.
#[repr(C)]
pub struct UiOut {
    pub pixels: *const u8,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub stride: u32,
}

/// What the panel asks of the runtime after a frame.
#[derive(Default)]
pub struct Actions {
    pub run: Option<String>,
}

pub type Output = Rc<RefCell<VecDeque<String>>>;

/// Lines kept in the output pane.
const OUTPUT_LINES: usize = 1000;

pub fn push(out: &Output, line: impl Into<String>) {
    let mut o = out.borrow_mut();
    for l in line.into().split('\n') {
        o.push_back(l.to_owned());
    }
    while o.len() > OUTPUT_LINES {
        o.pop_front();
    }
}

pub struct Panel {
    ctx: Context,
    scale: f32,
    font: (usize, usize, Vec<u8>),
    pixels: Vec<u8>,
    buttons: u32,
    code: String,
    filter: String,
    out: Output,
    scroll_down: bool,
    seen: usize,
    natives: Rc<Vec<(u64, u64, String)>>,
}

const START_CODE: &str = "-- Ctrl+Enter or Run. print() writes below.
-- native(0xHASH or 'NAME', args...) / native_f / native_v3 / native_raw
-- native_info('SET_CLOCK_TIME') / native_hash(name)
print(native_count .. ' natives, ' .. native_name_count .. ' named')
";

impl Panel {
    pub fn new(height: u32, out: Output, natives: Rc<Vec<(u64, u64, String)>>) -> Panel {
        // 1.0 at 1080p, 1.33 at 1440p, 2.0 at 2160p.
        let scale = (height as f32 / 1080.0).max(0.75);
        let mut ctx = Context::create();
        ctx.set_ini_filename(None);
        ctx.set_log_filename(None);
        ctx.set_clipboard_backend(WinClipboard);
        // Basic Latin plus Latin-1 and Latin Extended-A, so typed accented letters show.
        static RANGES: [u32; 3] = [0x20, 0x17F, 0];
        let config = FontConfig {
            size_pixels: (17.0 * scale).round(),
            oversample_h: 3,
            oversample_v: 2,
            glyph_ranges: imgui::FontGlyphRanges::from_slice(&RANGES),
            ..FontConfig::default()
        };
        // A system monospace font when there is one, else ImGui's own.
        let ttf = ["consola.ttf", "cour.ttf"]
            .iter()
            .find_map(|f| std::fs::read(std::path::Path::new("C:\\Windows\\Fonts").join(f)).ok());
        match &ttf {
            Some(data) => ctx.fonts().add_font(&[FontSource::TtfData { data, size_pixels: config.size_pixels, config: Some(config) }]),
            None => ctx.fonts().add_font(&[FontSource::DefaultFontData { config: Some(config) }]),
        };
        let font = {
            let t = ctx.fonts().build_alpha8_texture();
            (t.width as usize, t.height as usize, t.data.to_vec())
        };
        ctx.fonts().tex_id = TextureId::from(1usize);
        let style = ctx.style_mut();
        style.scale_all_sizes(scale);
        style.window_rounding = 0.0;
        style.child_rounding = 0.0;
        style.popup_rounding = 0.0;
        style.anti_aliased_lines = false;
        style.anti_aliased_fill = false;
        style.colors[StyleColor::WindowBg as usize] = [0.07, 0.08, 0.10, 1.0];
        style.colors[StyleColor::ChildBg as usize] = [0.05, 0.05, 0.06, 1.0];
        Panel {
            ctx,
            scale,
            font,
            pixels: Vec::new(),
            buttons: 0,
            code: START_CODE.to_owned(),
            filter: String::new(),
            out,
            scroll_down: true,
            seen: 0,
            natives,
        }
    }

    /// One frame: input in, picture out, and what to run.
    pub fn frame(&mut self, input: &UiIn) -> (UiOut, Actions) {
        let (w, h) = (input.width.max(64), input.height.max(64));
        let io = self.ctx.io_mut();
        io.display_size = [w as f32, h as f32];
        io.delta_time = input.dt.clamp(1e-4, 1.0);
        io.add_mouse_pos_event([input.mouse_x, input.mouse_y]);
        for (bit, b) in [(1, MouseButton::Left), (2, MouseButton::Right), (4, MouseButton::Middle)] {
            if (input.buttons ^ self.buttons) & bit != 0 {
                io.add_mouse_button_event(b, input.buttons & bit != 0);
            }
        }
        self.buttons = input.buttons;
        if input.wheel != 0.0 {
            io.add_mouse_wheel_event([0.0, input.wheel]);
        }
        let events: &[UiEvent] = if input.events.is_null() || input.nevents == 0 {
            &[]
        } else {
            // SAFETY: the host hands `nevents` events.
            unsafe { std::slice::from_raw_parts(input.events, input.nevents as usize) }
        };
        for e in events {
            match e.kind {
                0 => {
                    if let Some(c) = char::from_u32(e.code).filter(|c| *c >= ' ' && *c != '\u{7f}') {
                        io.add_input_character(c);
                    }
                }
                1 | 2 => {
                    let down = e.kind == 1;
                    for k in keys(e.code) {
                        io.add_key_event(k, down);
                    }
                }
                _ => {}
            }
        }

        // The panel: left part of the frame.
        let (px, py) = ((w as f32 * 0.03) as u32, (h as f32 * 0.06) as u32);
        let (pw, ph) = (((w as f32 * 0.55) as u32).min(w - px), ((h as f32 * 0.86) as u32).min(h - py));
        let s = self.scale;
        let mut actions = Actions::default();
        let out_len = self.out.borrow().len();
        if out_len != self.seen {
            self.seen = out_len;
            self.scroll_down = true;
        }
        {
            let Panel { ctx, code, filter, out, scroll_down, natives, .. } = self;
            let ui = ctx.new_frame();
            ui.window("VIctory Lua  (F2 to close)")
                .position([px as f32, py as f32], Condition::Always)
                .size([pw as f32, ph as f32], Condition::Always)
                .flags(WindowFlags::NO_RESIZE | WindowFlags::NO_MOVE | WindowFlags::NO_COLLAPSE | WindowFlags::NO_SAVED_SETTINGS)
                .build(|| {
                    let avail = ui.content_region_avail();
                    let ctrl = ui.io().key_ctrl;
                    ui.input_text_multiline("##kod", code, [avail[0], avail[1] * 0.42]).allow_tab_input(true).build();
                    let run_key = ctrl && ui.is_key_pressed(Key::Enter);
                    if ui.button("Run") || run_key {
                        actions.run = Some(code.clone());
                    }
                    ui.same_line();
                    if ui.button("Clear output") {
                        out.borrow_mut().clear();
                    }
                    ui.same_line();
                    if ui.button("Clear code") {
                        code.clear();
                    }
                    ui.same_line();
                    ui.text(format!("{} natives", natives.len()));

                    ui.set_next_item_width(200.0 * s);
                    ui.input_text("Find native (name, hash, rva, \"0 args\", \"-> int\")", filter).build();
                    let f = filter.trim().trim_start_matches("0x").to_ascii_lowercase();
                    ui.child_window("##natives").size([0.0, avail[1] * 0.18]).border(true).build(|| {
                        if f.is_empty() {
                            ui.text_disabled("Type part of a name, hash or RVA; click one to add it to the code.");
                            return;
                        }
                        let mut shown = 0;
                        for (hash, rva, label) in natives.iter() {
                            let (hash, rva) = (*hash, *rva);
                            let hs = format!("{hash:016x}");
                            let rs = format!("{rva:x}");
                            if !hs.contains(&f) && !rs.contains(&f) && !label.to_ascii_lowercase().contains(&f) {
                                continue;
                            }
                            if ui.selectable(format!("0x{hs}   rva 0x{rs}   {label}")) {
                                if !code.ends_with('\n') && !code.is_empty() {
                                    code.push('\n');
                                }
                                // A named native's label starts with its name: insert it by name.
                                let name = label.split_whitespace().next().filter(|w| {
                                    w.contains('_') && w.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                                });
                                match name {
                                    Some(name) => code.push_str(&format!("print(native_raw(\"{name}\"))\n")),
                                    None => code.push_str(&format!("print(native_raw(0x{hs}))\n")),
                                }
                            }
                            shown += 1;
                            if shown >= 300 {
                                ui.text_disabled("... (first 300)");
                                break;
                            }
                        }
                    });

                    ui.text("Output:");
                    ui.child_window("##out").size([0.0, 0.0]).border(true).build(|| {
                        for l in out.borrow().iter() {
                            ui.text(l);
                        }
                        if std::mem::take(scroll_down) {
                            ui.set_scroll_here_y_with_ratio(1.0);
                        }
                    });
                });
        }
        let draw = self.ctx.render();
        let need = pw as usize * ph as usize * 4;
        if self.pixels.len() != need {
            self.pixels = vec![0; need];
        }
        raster(draw, &self.font, &mut self.pixels, (px as i32, py as i32, pw as i32, ph as i32));
        (UiOut { pixels: self.pixels.as_ptr(), x: px, y: py, w: pw, h: ph, stride: pw * 4 }, actions)
    }
}

/// The Windows clipboard, as text (imgui-rs has none by itself).
struct WinClipboard;

#[link(name = "user32")]
unsafe extern "system" {
    fn OpenClipboard(owner: *mut std::ffi::c_void) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn GetClipboardData(format: u32) -> *mut std::ffi::c_void;
    fn SetClipboardData(format: u32, mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalAlloc(flags: u32, bytes: usize) -> *mut std::ffi::c_void;
    fn GlobalLock(mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    fn GlobalUnlock(mem: *mut std::ffi::c_void) -> i32;
    fn GlobalFree(mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
}

const CF_UNICODETEXT: u32 = 13;
const GMEM_MOVEABLE: u32 = 2;

impl imgui::ClipboardBackend for WinClipboard {
    fn get(&mut self) -> Option<String> {
        // SAFETY: the clipboard opened, read and closed in turn; the locked
        // memory is a NUL-terminated UTF-16 string.
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return None;
            }
            let mut text = None;
            let mem = GetClipboardData(CF_UNICODETEXT);
            if !mem.is_null() {
                let p = GlobalLock(mem) as *const u16;
                if !p.is_null() {
                    let mut n = 0;
                    while *p.add(n) != 0 {
                        n += 1;
                    }
                    text = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)).replace("\r\n", "\n"));
                    GlobalUnlock(mem);
                }
            }
            CloseClipboard();
            text
        }
    }

    fn set(&mut self, value: &str) {
        let wide: Vec<u16> = value.replace('\n', "\r\n").encode_utf16().chain([0]).collect();
        // SAFETY: a moveable block of the text's size, handed to the clipboard
        // (which then owns it) or freed.
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return;
            }
            EmptyClipboard();
            let mem = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2);
            if !mem.is_null() {
                let p = GlobalLock(mem) as *mut u16;
                if !p.is_null() {
                    std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
                    GlobalUnlock(mem);
                    if SetClipboardData(CF_UNICODETEXT, mem).is_null() {
                        GlobalFree(mem);
                    }
                } else {
                    GlobalFree(mem);
                }
            }
            CloseClipboard();
        }
    }
}

/// The ImGui keys for a virtual-key code (modifiers also as their mod keys).
fn keys(vk: u32) -> Vec<Key> {
    let k = match vk {
        0x08 => Key::Backspace,
        0x09 => Key::Tab,
        0x0D => Key::Enter,
        0x1B => Key::Escape,
        0x20 => Key::Space,
        0x21 => Key::PageUp,
        0x22 => Key::PageDown,
        0x23 => Key::End,
        0x24 => Key::Home,
        0x25 => Key::LeftArrow,
        0x26 => Key::UpArrow,
        0x27 => Key::RightArrow,
        0x28 => Key::DownArrow,
        0x2D => Key::Insert,
        0x2E => Key::Delete,
        0x10 | 0xA0 | 0xA1 => return vec![Key::LeftShift, Key::ModShift],
        0x11 | 0xA2 | 0xA3 => return vec![Key::LeftCtrl, Key::ModCtrl],
        0x12 | 0xA4 | 0xA5 => return vec![Key::LeftAlt, Key::ModAlt],
        0x41 => Key::A,
        0x43 => Key::C,
        0x56 => Key::V,
        0x58 => Key::X,
        0x59 => Key::Y,
        0x5A => Key::Z,
        _ => return Vec::new(),
    };
    vec![k]
}

fn edge(a: [f32; 2], b: [f32; 2], p: [f32; 2]) -> f32 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}

/// Software rasterisation of ImGui's triangles into `buf` (RGBA8), which
/// covers the frame rectangle `(ox, oy, w, h)`.
pub fn raster(draw: &DrawData, font: &(usize, usize, Vec<u8>), buf: &mut [u8], (ox, oy, w, h): (i32, i32, i32, i32)) {
    for px in buf.chunks_exact_mut(4) {
        px.copy_from_slice(&[18, 20, 26, 255]);
    }
    let (tw, th, tex) = (font.0, font.1, &font.2);
    for list in draw.draw_lists() {
        let vtx = list.vtx_buffer();
        let idx = list.idx_buffer();
        for cmd in list.commands() {
            let DrawCmd::Elements { count, cmd_params: DrawCmdParams { clip_rect, vtx_offset, idx_offset, .. } } = cmd
            else {
                continue;
            };
            let cx0 = (clip_rect[0].floor() as i32 - ox).max(0);
            let cy0 = (clip_rect[1].floor() as i32 - oy).max(0);
            let cx1 = (clip_rect[2].ceil() as i32 - ox).min(w);
            let cy1 = (clip_rect[3].ceil() as i32 - oy).min(h);
            if cx0 >= cx1 || cy0 >= cy1 {
                continue;
            }
            for t in (0..count).step_by(3) {
                let i = idx_offset + t;
                if i + 2 >= idx.len() {
                    break;
                }
                let v = |k: usize| -> &DrawVert { &vtx[vtx_offset + idx[i + k] as usize] };
                tri(v(0), v(1), v(2), (ox, oy), (cx0, cy0, cx1, cy1), w, buf, (tw, th, tex));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn tri(
    a: &DrawVert,
    b: &DrawVert,
    c: &DrawVert,
    (ox, oy): (i32, i32),
    (cx0, cy0, cx1, cy1): (i32, i32, i32, i32),
    w: i32,
    buf: &mut [u8],
    (tw, th, tex): (usize, usize, &[u8]),
) {
    let p = |v: &DrawVert| [v.pos[0] - ox as f32, v.pos[1] - oy as f32];
    let (p0, p1, p2) = (p(a), p(b), p(c));
    let area = edge(p0, p1, p2);
    if area.abs() < 1e-6 {
        return;
    }
    let x0 = (p0[0].min(p1[0]).min(p2[0]).floor() as i32).max(cx0);
    let x1 = (p0[0].max(p1[0]).max(p2[0]).ceil() as i32).min(cx1);
    let y0 = (p0[1].min(p1[1]).min(p2[1]).floor() as i32).max(cy0);
    let y1 = (p0[1].max(p1[1]).max(p2[1]).ceil() as i32).min(cy1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let same_col = a.col == b.col && b.col == c.col;
    let inv = 1.0 / area;
    for y in y0..y1 {
        let row = (y * w) as usize * 4;
        for x in x0..x1 {
            let q = [x as f32 + 0.5, y as f32 + 0.5];
            let (w0, w1, w2) = (edge(p1, p2, q) * inv, edge(p2, p0, q) * inv, edge(p0, p1, q) * inv);
            if w0 < 0.0 || w1 < 0.0 || w2 < 0.0 {
                continue;
            }
            let u = w0 * a.uv[0] + w1 * b.uv[0] + w2 * c.uv[0];
            let v = w0 * a.uv[1] + w1 * b.uv[1] + w2 * c.uv[1];
            // Bilinear: smooth glyph edges at any scale.
            let fx = (u * tw as f32 - 0.5).max(0.0);
            let fy = (v * th as f32 - 0.5).max(0.0);
            let (x0, y0) = ((fx as usize).min(tw - 1), (fy as usize).min(th - 1));
            let (x1, y1) = ((x0 + 1).min(tw - 1), (y0 + 1).min(th - 1));
            let (ax, ay) = (fx - x0 as f32, fy - y0 as f32);
            let at = |x: usize, y: usize| tex[y * tw + x] as f32;
            let top = at(x0, y0) * (1.0 - ax) + at(x1, y0) * ax;
            let bottom = at(x0, y1) * (1.0 - ax) + at(x1, y1) * ax;
            let ta = (top * (1.0 - ay) + bottom * ay) / 255.0;
            let col = if same_col {
                [a.col[0] as f32, a.col[1] as f32, a.col[2] as f32, a.col[3] as f32]
            } else {
                let m = |k: usize| w0 * a.col[k] as f32 + w1 * b.col[k] as f32 + w2 * c.col[k] as f32;
                [m(0), m(1), m(2), m(3)]
            };
            let sa = col[3] / 255.0 * ta;
            if sa <= 0.0 {
                continue;
            }
            let o = row + x as usize * 4;
            for k in 0..3 {
                buf[o + k] = (col[k] * sa + buf[o + k] as f32 * (1.0 - sa)).min(255.0) as u8;
            }
        }
    }
}
