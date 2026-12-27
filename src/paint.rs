//! The pictures of the pointer and of the marks around it.

use std::cell::RefCell;
use std::collections::HashMap;

use tiny_skia::{FillRule, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, SIZE};
use windows::Win32::Graphics::Gdi::*;

use crate::overlay::Key;

pub type Colour = (u8, u8, u8);

/// One colour for each agent that works at the same time. White text reads well on all.
const COLOURS: [Colour; 10] = [
    (217, 119, 87), (108, 92, 231), (16, 152, 110), (214, 62, 140), (30, 128, 222),
    (184, 124, 8), (13, 148, 166), (205, 60, 60), (142, 84, 204), (92, 128, 40),
];
const WHITE: Colour = (255, 255, 255);
const BLACK: Colour = (0, 0, 0);
const INK: Colour = (27, 25, 32);
const AMBER: Colour = (245, 176, 65);
/// The height of most letters, before scaling.
const LETTERS: f32 = 13.0;

pub fn colour_of(slot: usize) -> Colour {
    COLOURS[slot % COLOURS.len()]
}

/// The letters of Windows itself, which joins those of Arabic and finds a font for every script.
struct Letters {
    dc: HDC,
    fonts: HashMap<i32, HFONT>,
}

/// Letters are drawn this many times too large and then made smaller: Windows bends small ones to
/// the pixels.
const FINE: f32 = 4.0;

impl Letters {
    /// Runs `work` with a device that writes letters of a size, times `FINE`.
    fn with<T>(size: f32, work: impl FnOnce(HDC) -> T) -> T {
        thread_local! {
            static LETTERS: RefCell<Letters> = RefCell::new(Letters { dc: unsafe { CreateCompatibleDC(None) }, fonts: HashMap::new() });
        }
        LETTERS.with_borrow_mut(|letters| unsafe {
            let size = (size * FINE).round() as i32;
            let make = || CreateFontW(-size, 0, 0, 0, 600, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, 0, w!("Segoe UI"));
            SelectObject(letters.dc, (*letters.fonts.entry(size).or_insert_with(make)).into());
            work(letters.dc)
        })
    }
}

impl Drop for Letters {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.dc);
            for font in self.fonts.values() {
                let _ = DeleteObject((*font).into());
            }
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn paint(colour: Colour, alpha: u8) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(colour.0, colour.1, colour.2, alpha);
    p.anti_alias = true;
    p
}

fn fill(pixmap: &mut Pixmap, shape: &Path, colour: Colour, alpha: u8, offset: (f32, f32)) {
    let at = Transform::from_translate(offset.0, offset.1);
    pixmap.fill_path(shape, &paint(colour, alpha), FillRule::Winding, at, None);
}

fn outline(pixmap: &mut Pixmap, shape: &Path, colour: Colour, alpha: u8, width: f32, offset: (f32, f32)) {
    let stroke = Stroke { width, line_join: LineJoin::Round, ..Default::default() };
    let at = Transform::from_translate(offset.0, offset.1);
    pixmap.stroke_path(shape, &paint(colour, alpha), &stroke, at, None);
}

fn rounded(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let k = r * 0.5523;
    let mut p = PathBuilder::new();
    p.move_to(x + r, y);
    p.line_to(x + w - r, y);
    p.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    p.line_to(x + w, y + h - r);
    p.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    p.line_to(x + r, y + h);
    p.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    p.line_to(x, y + r);
    p.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    p.close();
    p.finish()
}

fn text_width(text: &str, size: f32) -> f32 {
    let mut room = SIZE::default();
    let _ = Letters::with(size, |dc| unsafe { GetTextExtentPoint32W(dc, &wide(text), &mut room) });
    room.cx as f32 / FINE
}

/// The text on one line, cut to a width.
fn fitting(text: &str, size: f32, widest: f32) -> String {
    let text = crate::page::squeeze(text);
    if text_width(&text, size) <= widest {
        return text;
    }
    let (letters, mut fits, mut room) = (wide(&text), 0, SIZE::default());
    let most = ((widest - text_width("…", size)).max(0.0) * FINE) as i32;
    let _ = Letters::with(size, |dc| unsafe { GetTextExtentExPointW(dc, windows::core::PCWSTR(letters.as_ptr()), letters.len() as i32, most, Some(&mut fits), None, &mut room) });
    let mut used = 0;
    let kept: String = text.chars().take_while(|c| { used += c.len_utf16() as i32; used <= fits }).collect();
    format!("{}…", kept.trim_end())
}

/// White text of a given strength. `y` is the line the letters stand on.
fn write(pixmap: &mut Pixmap, text: &str, size: f32, x: f32, y: f32, alpha: u32) {
    let (w, h, above) = (text_width(text, size) as i32 + 3, (size * 2.0) as i32, (size * 1.4) as i32);
    let (left, top) = (x.floor() as i32, y.round() as i32 - above);
    let fine = FINE as i32;
    Letters::with(size, |dc| unsafe {
        let header = BITMAPINFOHEADER { biWidth: w * fine, biHeight: -h * fine, biPlanes: 1, biBitCount: 32, ..Default::default() };
        let info = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, ..header }, ..Default::default() };
        let mut bits = std::ptr::null_mut();
        let Ok(bitmap) = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) else { return };
        let old = SelectObject(dc, bitmap.into());
        SetTextColor(dc, COLORREF(0xff_ffff));
        SetBkMode(dc, TRANSPARENT);
        SetTextAlign(dc, TA_BASELINE);
        let _ = TextOutW(dc, (x.fract() * FINE) as i32, above * fine, &wide(text));
        let _ = GdiFlush();
        let drawn = std::slice::from_raw_parts(bits.cast::<[u8; 4]>(), (w * h * fine * fine) as usize);
        let mut coverage = vec![0u32; (w * h) as usize];
        for (i, dot) in drawn.iter().enumerate().filter(|(_, dot)| dot[1] > 0) {
            let (column, row) = (i as i32 % (w * fine), i as i32 / (w * fine));
            coverage[(row / fine * w + column / fine) as usize] += dot[1] as u32;
        }
        let (across, down) = (pixmap.width() as i32, pixmap.height() as i32);
        let data = pixmap.data_mut();
        for (i, c) in coverage.into_iter().enumerate().filter(|(_, c)| *c > 0) {
            let (px, py) = (left + i as i32 % w, top + i as i32 / w);
            if px < 0 || py < 0 || px >= across || py >= down {
                continue;
            }
            let a = c / (fine * fine) as u32 * alpha / 255;
            for channel in &mut data[((py * across + px) * 4) as usize..][..4] {
                *channel = (a + *channel as u32 * (255 - a) / 255) as u8;
            }
        }
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap.into());
    })
}

/// The frame around the window: a soft glow that fades towards the inside, then a crisp line.
pub fn frame(colour: Colour, w: i32, h: i32, scale: f32, maximized: bool) -> Option<Pixmap> {
    let mut pixmap = Pixmap::new(w.max(1) as u32, h.max(1) as u32)?;
    let (w, h) = (w as f32, h as f32);
    let corner = if maximized { 0.0 } else { 8.0 * scale };
    for (width, alpha) in [(26.0, 7), (20.0, 9), (14.0, 14), (9.0, 22), (5.0, 40), (2.5, 255)] {
        let width = width * scale;
        if let Some(shape) = rounded(width / 2.0, width / 2.0, w - width, h - width, corner) {
            outline(&mut pixmap, &shape, colour, alpha, width, (0.0, 0.0));
        }
    }
    Some(pixmap)
}

/// A comet's tail along points, thin and faint at the first. Returns it with its place.
pub fn trail(points: &[(f32, f32)], colour: Colour, scale: f32) -> Option<(Pixmap, (i32, i32))> {
    let pad = 6.0 * scale;
    let low = |pick: fn(&(f32, f32)) -> f32| (points.iter().map(pick).fold(f32::MAX, f32::min) - pad).floor();
    let high = |pick: fn(&(f32, f32)) -> f32| points.iter().map(pick).fold(f32::MIN, f32::max) + pad;
    let (left, top) = (low(|p| p.0), low(|p| p.1));
    let mut pixmap = Pixmap::new((high(|p| p.0) - left) as u32 + 1, (high(|p| p.1) - top) as u32 + 1)?;
    let pieces = (points.len() - 1) as f32;
    for (i, pair) in points.windows(2).enumerate() {
        let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
        let (dx, dy) = (x1 - x0, y1 - y0);
        let long = dx.hypot(dy).max(0.01);
        let across = |t: f32| (-dy / long * t * 2.6 * scale, dx / long * t * 2.6 * scale);
        let (t0, t1) = (i as f32 / pieces, (i + 1) as f32 / pieces);
        let (a, b) = (across(t0), across(t1));
        let mut piece = PathBuilder::new();
        piece.move_to(x0 + a.0, y0 + a.1);
        piece.line_to(x1 + b.0, y1 + b.1);
        piece.line_to(x1 - b.0, y1 - b.1);
        piece.line_to(x0 - a.0, y0 - a.1);
        piece.close();
        if let Some(piece) = piece.finish() {
            fill(&mut pixmap, &piece, colour, (t1 * t1 * 190.0) as u8, (-left, -top));
        }
    }
    Some((pixmap, (left as i32, top as i32)))
}

/// The light around an element, with room for its glow on every side.
pub fn spot(colour: Colour, w: i32, h: i32, pad: i32, scale: f32) -> Option<Pixmap> {
    let mut pixmap = Pixmap::new((w + pad * 2) as u32, (h + pad * 2) as u32)?;
    let gap = 3.0 * scale;
    let corner = pad as f32 - gap;
    let shape = rounded(corner, corner, w as f32 + gap * 2.0, h as f32 + gap * 2.0, 7.0 * scale)?;
    fill(&mut pixmap, &shape, colour, 24, (0.0, 0.0));
    outline(&mut pixmap, &shape, colour, 46, 7.0 * scale, (0.0, 0.0));
    outline(&mut pixmap, &shape, colour, 240, 2.0 * scale, (0.0, 0.0));
    Some(pixmap)
}

/// The pointer with its label. Its tip is `pad` from the left and the top. `ripple` runs from
/// 0 to 1 after a click.
pub fn pointer(colour: Colour, text: &str, scale: f32, pad: f32, ripple: Option<f32>) -> Option<Pixmap> {
    let size = LETTERS * scale;
    let long = text_width(text, size);
    let wide = long + 60.0 * scale;
    let mut pixmap = Pixmap::new((pad + wide) as u32 + 4, (pad + 58.0 * scale) as u32)?;
    // A press makes the arrow dip, and two rings run out from its tip.
    let press = ripple.map_or(0.0, |t| (1.0 - t * 2.6).max(0.0));
    if let Some(t) = ripple {
        for (delay, alpha) in [(0.0, 1.0), (0.22, 0.55)] {
            let t = ((t - delay) / (1.0 - delay)).max(0.0);
            let eased = 1.0 - (1.0 - t).powi(2);
            if let Some(ring) = PathBuilder::from_circle(pad, pad, (5.0 + 24.0 * eased) * scale) {
                let fade = (1.0 - t) * 255.0 * alpha;
                fill(&mut pixmap, &ring, colour, (fade / 5.0) as u8, (0.0, 0.0));
                outline(&mut pixmap, &ring, colour, fade as u8, 2.4 * scale, (0.0, 0.0));
            }
        }
    }
    // The arrow everyone knows, in the agent's colour, with its tip on the spot.
    let k = (1.3 - 0.2 * press) * scale;
    let mut arrow = PathBuilder::new();
    arrow.move_to(pad, pad);
    for (x, y) in [(0.0, 17.2), (4.4, 13.3), (7.5, 20.0), (10.5, 18.6), (7.5, 12.2), (13.2, 12.2)] {
        arrow.line_to(pad + x * k, pad + y * k);
    }
    arrow.close();
    let arrow = arrow.finish()?;
    outline(&mut pixmap, &arrow, BLACK, 26, 6.0 * scale, (0.8 * scale, 2.4 * scale));
    outline(&mut pixmap, &arrow, BLACK, 60, 3.0 * scale, (0.8 * scale, 1.8 * scale));
    outline(&mut pixmap, &arrow, WHITE, 255, 2.4 * scale, (0.0, 0.0));
    fill(&mut pixmap, &arrow, colour, 255, (0.0, 0.0));
    let (x, y, h) = (pad + 15.0 * scale, pad + 21.0 * scale, 23.0 * scale);
    let shape = rounded(x, y, long + 18.0 * scale, h, h / 2.0)?;
    fill(&mut pixmap, &shape, BLACK, 60, (0.0, 1.5 * scale));
    fill(&mut pixmap, &shape, colour, 255, (0.0, 0.0));
    outline(&mut pixmap, &shape, WHITE, 150, scale, (0.0, 0.0));
    write(&mut pixmap, text, size, x + 9.0 * scale, y + h * 0.5 + size * 0.36, 255);
    Some(pixmap)
}

/// A dark plate with a thin line in the agent's colour, and a shadow in the `margin` around it.
fn plate(colour: Colour, (w, h): (f32, f32), margin: f32, corner: f32, scale: f32) -> Option<Pixmap> {
    let mut pixmap = Pixmap::new((w + margin * 2.0) as u32 + 1, (h + margin * 2.0) as u32 + 1)?;
    let body = rounded(margin, margin, w, h, corner)?;
    outline(&mut pixmap, &body, BLACK, 18, 9.0 * scale, (0.0, 2.0 * scale));
    outline(&mut pixmap, &body, BLACK, 30, 4.0 * scale, (0.0, 1.5 * scale));
    fill(&mut pixmap, &body, INK, 244, (0.0, 0.0));
    outline(&mut pixmap, &body, colour, 200, 1.2 * scale, (0.0, 0.0));
    Some(pixmap)
}

/// The dot that tells who is at work. `beat` moves it between faint and full.
fn dot(pixmap: &mut Pixmap, colour: Colour, (x, y): (f32, f32), beat: f32, scale: f32) -> Option<()> {
    fill(pixmap, &PathBuilder::from_circle(x, y, (4.0 + 4.0 * beat) * scale)?, colour, 70, (0.0, 0.0));
    fill(pixmap, &PathBuilder::from_circle(x, y, 4.0 * scale)?, colour, 255, (0.0, 0.0));
    Some(())
}

/// Left, top, right and bottom of something to press.
pub type Place = (f32, f32, f32, f32);

/// A round button. Returns its place.
fn button(pixmap: &mut Pixmap, text: &str, (x, y, w, h): (f32, f32, f32, f32), (colour, alpha): (Colour, u8), scale: f32) -> Option<Place> {
    let size = LETTERS * scale;
    fill(pixmap, &rounded(x, y, w, h, h / 2.0)?, colour, alpha, (0.0, 0.0));
    write(pixmap, text, size, x + (w - text_width(text, size)) / 2.0, y + h / 2.0 + size * 0.36, 240);
    Some((x, y, x + w, y + h))
}

/// A shield with a tick while Claude asks before it buys or deletes, struck out while it does not.
fn shield(pixmap: &mut Pixmap, (x, y): (f32, f32), asks: bool, lit: bool, scale: f32) -> Option<()> {
    let at = |dx: f32, dy: f32| (x + dx * scale, y + dy * scale);
    let mut body = PathBuilder::new();
    let ((ax, ay), (bx, by), (cx, cy), (dx, dy)) = (at(0.0, -7.5), at(6.2, -5.0), at(6.2, 3.0), at(0.0, 7.5));
    body.move_to(ax, ay);
    body.line_to(bx, by);
    body.cubic_to(cx, cy - 2.5 * scale, cx - 1.6 * scale, cy + 2.4 * scale, dx, dy);
    let ((ex, ey), (fx, fy)) = (at(-6.2, 3.0), at(-6.2, -5.0));
    body.cubic_to(ex + 1.6 * scale, ey + 2.4 * scale, ex, ey - 2.5 * scale, fx, fy);
    body.close();
    let (colour, alpha) = if asks { (WHITE, if lit { 255 } else { 170 }) } else { (AMBER, 255) };
    outline(pixmap, &body.finish()?, colour, alpha, 1.4 * scale, (0.0, 0.0));
    let strokes = if asks { [at(-2.8, 0.0), at(-0.7, 2.2), at(3.0, -2.2)] } else { [at(-7.0, -6.5), at(0.0, 0.0), at(7.0, 6.5)] };
    let mut mark = PathBuilder::new();
    mark.move_to(strokes[0].0, strokes[0].1);
    strokes[1..].iter().for_each(|p| mark.line_to(p.0, p.1));
    outline(pixmap, &mark.finish()?, colour, alpha, 1.5 * scale, (0.0, 0.0));
    Some(())
}

/// How the badge and the card of an agent look at a moment.
pub struct Look<'a> {
    pub colour: Colour,
    pub label: &'a str,
    /// The key under the user's mouse.
    pub over: Option<Key>,
    /// Moves the dot between faint and full.
    pub beat: f32,
    pub widest: f32,
    pub scale: f32,
}

/// A picture, and where the keys on it are.
pub type Panel = (Pixmap, Vec<(Key, Place)>);

/// The badge: who is at work, on what, the shield and a Stop button.
pub fn badge(look: &Look, text: &str, asks: bool) -> Option<Panel> {
    let Look { colour, label, over, beat, widest, scale } = *look;
    let size = LETTERS * scale;
    let (margin, h) = (8.0 * scale, 34.0 * scale);
    let stop = text_width("Stop", size) + 22.0 * scale;
    let name = text_width(label, size);
    let around = 83.0 * scale;
    let text = fitting(text, size, widest - name - stop - around - margin * 2.0);
    let w = name + text_width(&text, size) + stop + around;
    let mut pixmap = plate(colour, (w, h), margin, h / 2.0, scale)?;
    let (line, middle) = (margin + h * 0.5 + size * 0.36, margin + h / 2.0);
    dot(&mut pixmap, colour, (margin + 16.0 * scale, middle), beat, scale)?;
    let x = margin + 28.0 * scale;
    write(&mut pixmap, label, size, x, line, 255);
    write(&mut pixmap, &text, size, x + name + 10.0 * scale, line, 178);
    let from = margin + w - stop - 5.0 * scale;
    let at = from - 16.0 * scale;
    shield(&mut pixmap, (at, middle), asks, over == Some(Key::Shield), scale)?;
    let strength = if over == Some(Key::Stop) { 70 } else { 34 };
    let stops = button(&mut pixmap, "Stop", (from, margin + 5.0 * scale, stop, h - 10.0 * scale), (WHITE, strength), scale)?;
    Some((pixmap, vec![(Key::Stop, stops), (Key::Shield, (at - 11.0 * scale, margin, at + 11.0 * scale, margin + h))]))
}

/// A few words in a bubble.
pub fn hint(colour: Colour, text: &str, scale: f32) -> Option<Pixmap> {
    let size = 12.0 * scale;
    let (margin, h) = (8.0 * scale, 28.0 * scale);
    let mut pixmap = plate(colour, (text_width(text, size) + 26.0 * scale, h), margin, 9.0 * scale, scale)?;
    write(&mut pixmap, text, size, margin + 13.0 * scale, margin + h / 2.0 + size * 0.36, 230);
    Some(pixmap)
}

/// What Claude asks the user before a click.
pub struct Question {
    /// What it wants to do, like `Press "Place order"?`
    pub what: String,
    pub why: String,
}

/// The card with a question, and where its buttons are. `left` is the part of the time that is left.
pub fn card(look: &Look, question: &Question, left: f32) -> Option<Panel> {
    let Look { colour, label, over, beat, widest, scale } = *look;
    let s = |v: f32| v * scale;
    let (size, margin, pad) = (LETTERS * scale, s(8.0), s(20.0));
    let inner = (text_width(&question.what, s(18.0)).max(text_width(&question.why, size)) + pad * 2.0).clamp(s(400.0), s(560.0));
    let (w, h) = (inner.min(widest - margin * 2.0), s(146.0));
    let mut pixmap = plate(colour, (w, h), margin, s(16.0), scale)?;
    let (x, y) = (margin + pad, margin);
    dot(&mut pixmap, colour, (x + s(4.0), y + s(24.0)), beat, scale)?;
    write(&mut pixmap, label, size, x + s(16.0), y + s(28.5), 255);
    write(&mut pixmap, "asks you first", size, x + s(22.0) + text_width(label, size), y + s(28.5), 150);
    write(&mut pixmap, &fitting(&question.what, s(18.0), w - pad * 2.0), s(18.0), x, y + s(57.0), 255);
    write(&mut pixmap, &fitting(&question.why, size, w - pad * 2.0), size, x, y + s(78.0), 165);

    let (top, high) = (y + s(96.0), s(32.0));
    let light = |key: Key, (rest, lit): (u8, u8)| if over == Some(key) { lit } else { rest };
    let wide = |text: &str, room: f32| text_width(text, size) + s(room);
    let (allow, no, never) = (wide("Allow", 44.0), wide("No", 44.0), wide("Don't ask again", 24.0));
    let from = margin + w - s(12.0) - never;
    let keys = vec![
        (Key::Allow, button(&mut pixmap, "Allow", (x, top, allow, high), (colour, 255), scale)?),
        (Key::No, button(&mut pixmap, "No", (x + allow + s(8.0), top, no, high), (WHITE, light(Key::No, (34, 70))), scale)?),
        (Key::Always, button(&mut pixmap, "Don't ask again", (from, top, never, high), (WHITE, light(Key::Always, (0, 34))), scale)?),
    ];
    if over == Some(Key::Allow) {
        outline(&mut pixmap, &rounded(x, top, allow, high, high / 2.0)?, WHITE, 210, s(1.6), (0.0, 0.0));
    }
    let track = rounded(x, y + h - s(8.0), (w - pad * 2.0) * left.clamp(0.02, 1.0), s(2.0), s(1.0))?;
    fill(&mut pixmap, &track, colour, 190, (0.0, 0.0));
    Some((pixmap, keys))
}

/// Writes the numbers of controls onto a picture, each at the corner of its control. The
/// places are points of the picture: left, top, width and height.
pub fn marks(pixmap: &mut Pixmap, marks: &[(u32, [f32; 4])], colour: Colour) {
    let size = 12.0;
    for (number, [x, y, w, h]) in marks {
        if let Some(shape) = rounded(*x, *y, *w, *h, 3.0) {
            outline(pixmap, &shape, colour, 210, 1.5, (0.0, 0.0));
        }
        let text = number.to_string();
        let wide = text_width(&text, size) + 6.0;
        let (left, top) = (x.min(pixmap.width() as f32 - wide).max(0.0), (y - 7.0).max(0.0));
        if let Some(tag) = rounded(left, top, wide, 14.0, 3.0) {
            fill(pixmap, &tag, colour, 255, (0.0, 0.0));
        }
        write(pixmap, &text, size, left + 3.0, top + 11.0, 255);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_is_cut_to_fit_the_badge() {
        let look = Look { colour: COLOURS[0], label: "Claude", over: None, beat: 0.5, widest: 400.0, scale: 1.0 };
        let (short, _) = badge(&look, "reading", true).unwrap();
        let (long, keys) = badge(&look, &"many words ".repeat(40), true).unwrap();
        assert!(short.width() < long.width() && long.width() <= 401);
        assert!(keys.iter().all(|(_, place)| place.0 > 0.0 && place.2 < long.width() as f32));
    }

    #[test]
    fn letters_of_every_script_show() {
        for text in ["Pay", "حذف", "購入", "Удалить"] {
            let mut pixmap = Pixmap::new(200, 40).unwrap();
            write(&mut pixmap, text, 18.0, 4.0, 26.0, 255);
            assert!(pixmap.data().iter().filter(|b| **b > 128).count() > 100, "{text}");
        }
    }

    #[test]
    fn the_buttons_of_the_card_lie_apart() {
        let question = Question { what: format!("Press {:?}?", "Place order ".repeat(20)), why: "why".into() };
        let look = Look { colour: COLOURS[2], label: "Claude", over: Some(Key::No), beat: 0.5, widest: 620.0, scale: 1.5 };
        let (picture, keys) = card(&look, &question, 0.5).unwrap();
        assert!(keys.windows(2).all(|two| two[0].1.2 < two[1].1.0));
        assert!(keys.last().unwrap().1.2 < picture.width() as f32 && picture.width() <= 621);
    }

    #[test]
    fn a_trail_knows_its_place() {
        let (picture, at) = trail(&[(100.0, 50.0), (150.0, 80.0), (220.0, 60.0)], COLOURS[1], 1.0).unwrap();
        assert_eq!(at, (94, 44));
        assert!(picture.width() >= 132 && picture.height() >= 42);
    }
}
