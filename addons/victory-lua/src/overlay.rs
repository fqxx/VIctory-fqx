//! The in-game trainer menu a script shows with `menu_show`: a small box
//! drawn with GDI into a bitmap, only when its contents change. The game's
//! input is not taken.
use std::ffi::c_void;

use crate::ui::{UiIn, UiOut};

/// One menu as a script describes it, every frame it should be shown.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Menu {
    pub title: String,
    /// Label and right-hand value per row.
    pub items: Vec<(String, String)>,
    /// Selected row, 0-based.
    pub selected: usize,
    pub footer: String,
}

/// The last picture: redrawn only when the menu or the frame height changes.
#[derive(Default)]
pub struct Cache {
    drawn: Option<(Menu, u32)>,
    pixels: Vec<u8>,
    w: u32,
    h: u32,
    x: u32,
    y: u32,
}

/// Rows shown at once; the list scrolls past that.
const VISIBLE: usize = 14;

impl Cache {
    /// The picture for this frame: `None` when no menu is shown; the flag
    /// says whether the pixels changed since the last call.
    pub fn frame(&mut self, menu: Option<&Menu>, input: &UiIn) -> Option<(UiOut, bool)> {
        let menu = menu?;
        let fresh = self.drawn.as_ref().is_none_or(|(m, h)| m != menu || *h != input.height);
        if fresh {
            self.draw(menu, input.width, input.height);
            self.drawn = Some((menu.clone(), input.height));
        }
        if self.pixels.is_empty() {
            return None;
        }
        Some((UiOut { pixels: self.pixels.as_ptr(), x: self.x, y: self.y, w: self.w, h: self.h, stride: self.w * 4 }, fresh))
    }

    fn draw(&mut self, menu: &Menu, width: u32, height: u32) {
        let s = (height as f32 / 1080.0).max(0.5);
        let px = |v: f32| (v * s).round() as i32;
        let (row, head, foot, pad) = (px(30.0), px(46.0), px(28.0), px(12.0));
        let w = px(440.0).min(width as i32 - 2).max(64);
        let first = menu.selected.saturating_sub(VISIBLE - 1).min(menu.items.len().saturating_sub(VISIBLE));
        let rows = menu.items.len().clamp(1, VISIBLE) as i32;
        let h = (head + rows * row + foot).min(height as i32 - 2).max(16);
        let (Ok(wu), Ok(hu)) = (u32::try_from(w), u32::try_from(h)) else { return };
        let mut pix = vec![0u8; (wu * hu * 4) as usize];
        let fill = |pix: &mut [u8], x0: i32, y0: i32, x1: i32, y1: i32, c: [u8; 3]| {
            for y in y0.max(0)..y1.min(h) {
                for x in x0.max(0)..x1.min(w) {
                    let i = ((y * w + x) * 4) as usize;
                    pix[i..i + 4].copy_from_slice(&[c[2], c[1], c[0], 0]); // BGRX, as GDI
                }
            }
        };
        fill(&mut pix, 0, 0, w, h, [18, 18, 22]);
        fill(&mut pix, 0, 0, w, head, [120, 40, 160]);
        let sel = menu.selected.checked_sub(first).filter(|&i| i < VISIBLE && menu.selected < menu.items.len());
        if let Some(i) = sel {
            let y = head + i as i32 * row;
            fill(&mut pix, 0, y, w, y + row, [235, 235, 235]);
        }
        fill(&mut pix, 0, h - foot, w, h, [30, 30, 36]);

        let mut texts: Vec<Text> = vec![Text { x: pad, y: (head - px(26.0)) / 2, right: false, big: true, rgb: [255, 255, 255], s: menu.title.clone() }];
        for (i, (label, value)) in menu.items.iter().enumerate().skip(first).take(VISIBLE) {
            let y = head + (i - first) as i32 * row + (row - px(20.0)) / 2;
            let rgb = if Some(i - first) == sel { [20, 20, 20] } else { [230, 230, 230] };
            texts.push(Text { x: pad, y, right: false, big: false, rgb, s: label.clone() });
            if !value.is_empty() {
                texts.push(Text { x: w - pad, y, right: true, big: false, rgb, s: value.clone() });
            }
        }
        let footer = if menu.footer.is_empty() { format!("{}/{}", (menu.selected + 1).min(menu.items.len()), menu.items.len()) } else { menu.footer.clone() };
        texts.push(Text { x: pad, y: h - foot + (foot - px(18.0)) / 2, right: false, big: false, rgb: [160, 160, 170], s: footer });
        gdi_text(&mut pix, w, h, s, &texts);

        // BGRX to RGBA, opaque.
        for p in pix.chunks_exact_mut(4) {
            p.swap(0, 2);
            p[3] = 255;
        }
        let (x, y) = (px(40.0).min(width as i32 - w).max(0) as u32, px(110.0).min(height as i32 - h).max(0) as u32);
        (self.pixels, self.w, self.h, self.x, self.y) = (pix, wu, hu, x, y);
    }
}

struct Text {
    x: i32,
    y: i32,
    right: bool,
    big: bool,
    rgb: [u8; 3],
    s: String,
}

#[repr(C)]
struct BitmapInfoHeader {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    x_ppm: i32,
    y_ppm: i32,
    clr_used: u32,
    clr_important: u32,
}

#[repr(C)]
struct Size {
    cx: i32,
    cy: i32,
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
    fn DeleteDC(hdc: *mut c_void) -> i32;
    fn CreateDIBSection(hdc: *mut c_void, bmi: *const BitmapInfoHeader, usage: u32, bits: *mut *mut c_void, section: *mut c_void, offset: u32) -> *mut c_void;
    fn SelectObject(hdc: *mut c_void, obj: *mut c_void) -> *mut c_void;
    fn DeleteObject(obj: *mut c_void) -> i32;
    fn CreateFontW(h: i32, w: i32, esc: i32, orient: i32, weight: i32, italic: u32, underline: u32, strike: u32, charset: u32, out: u32, clip: u32, quality: u32, pitch: u32, face: *const u16) -> *mut c_void;
    fn SetTextColor(hdc: *mut c_void, color: u32) -> u32;
    fn SetBkMode(hdc: *mut c_void, mode: i32) -> i32;
    fn TextOutW(hdc: *mut c_void, x: i32, y: i32, s: *const u16, n: i32) -> i32;
    fn GetTextExtentPoint32W(hdc: *mut c_void, s: *const u16, n: i32, size: *mut Size) -> i32;
    fn GdiFlush() -> i32;
}

/// Draws `texts` onto `pix` (top-down BGRX, `w` x `h`) with GDI.
fn gdi_text(pix: &mut [u8], w: i32, h: i32, s: f32, texts: &[Text]) {
    // SAFETY: plain GDI calls on objects made and freed here; the DIB is
    // `w * h * 4` bytes, the same as `pix`.
    unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        if dc.is_null() {
            return;
        }
        let bmi = BitmapInfoHeader {
            size: std::mem::size_of::<BitmapInfoHeader>() as u32,
            width: w,
            height: -h, // top-down
            planes: 1,
            bit_count: 32,
            compression: 0,
            size_image: 0,
            x_ppm: 0,
            y_ppm: 0,
            clr_used: 0,
            clr_important: 0,
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(dc, &bmi, 0, &mut bits, std::ptr::null_mut(), 0);
        if dib.is_null() || bits.is_null() {
            DeleteDC(dc);
            return;
        }
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, pix.len());
        dst.copy_from_slice(pix);
        let old_bmp = SelectObject(dc, dib);
        let face: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
        // 5 = CLEARTYPE_QUALITY; 600 / 400 = semibold / normal.
        let big = CreateFontW(-((26.0 * s) as i32), 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr());
        let small = CreateFontW(-((19.0 * s) as i32), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr());
        SetBkMode(dc, 1); // TRANSPARENT
        let old_font = SelectObject(dc, small);
        for t in texts {
            SelectObject(dc, if t.big { big } else { small });
            SetTextColor(dc, u32::from(t.rgb[0]) | u32::from(t.rgb[1]) << 8 | u32::from(t.rgb[2]) << 16);
            let u: Vec<u16> = t.s.encode_utf16().collect();
            let mut x = t.x;
            if t.right {
                let mut sz = Size { cx: 0, cy: 0 };
                GetTextExtentPoint32W(dc, u.as_ptr(), u.len() as i32, &mut sz);
                x -= sz.cx;
            }
            TextOutW(dc, x, t.y, u.as_ptr(), u.len() as i32);
        }
        GdiFlush();
        pix.copy_from_slice(dst);
        SelectObject(dc, old_font);
        SelectObject(dc, old_bmp);
        DeleteObject(big);
        DeleteObject(small);
        DeleteObject(dib);
        DeleteDC(dc);
    }
}
