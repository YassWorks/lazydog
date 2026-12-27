//! Claude's own pointer, and the marks on the window it works in.
//!
//! They are drawn on a see-through sheet that covers the Firefox window, takes no clicks and
//! never the focus. It sits directly above that window, so whatever covers Firefox covers it
//! too. The sheet stays in place and is only drawn anew: a window that moves would make Windows
//! send mouse messages to whatever lies under the user's own mouse. The badge with its buttons,
//! and the card with a question, are on a second, small sheet that takes clicks.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::page::same_rect;
use crate::paint::{self, Colour, Look, Question};
use crate::win;

/// With nothing to do for this long, the marks go away.
const REST_AFTER: Duration = Duration::from_secs(30);
/// Seconds that marks take to come and go, and that the rings of a click run.
const FADE: f32 = 0.2;
const RIPPLE: f32 = 0.38;
/// The height of the sheet with the badge, before scaling: room for the card.
const ROOM: f32 = 166.0;

/// Whether Claude asks the user before it spends money or deletes something. Only the user changes
/// this, on the badge or in the settings, and then for all agents of this server.
pub static ASKS: AtomicBool = AtomicBool::new(true);

/// What the user can press on the badge and on the card.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Key {
    Stop,
    Shield,
    Allow,
    No,
    Always,
}

/// What the marks on the screen tell the work.
#[derive(Default)]
pub struct Signals {
    /// The user pressed Stop.
    pub stop: AtomicBool,
    /// The user's answer to the question on the card.
    pub answer: Mutex<Option<bool>>,
    /// The user's real mouse moved over the window since this was last cleared.
    pub real_mouse: AtomicBool,
    /// Why the user could not see the window for a while since this was last taken.
    pub away: Mutex<Option<win::Absence>>,
}

enum Cmd {
    /// Work in this window. The flag says to stop keeping it on top once the work rests.
    Attach(isize, bool),
    /// Glide to a point of the screen, with a word about what is being done there.
    Move { at: (i32, i32), doing: String, detail: String, around: Option<RECT>, hold: Duration },
    /// Asks how long the pointer still has to go.
    Left(Sender<Duration>),
    Click,
    Unlight,
    Say(String),
    /// Claude's own words for the user.
    Note(String),
    /// Shows a question about something at a place, for so long, or takes it away.
    Ask(Option<(Question, RECT, Duration)>),
    /// Whether steps are running, or Claude is thinking between them.
    Busy(bool),
    Rest,
    Quit,
}

pub struct Overlay {
    tx: Sender<Cmd>,
    thread: Option<JoinHandle<()>>,
}

impl Overlay {
    /// With `quiet`, only questions are shown.
    pub fn start(slot: usize, label: String, signals: Arc<Signals>, quiet: bool) -> Overlay {
        let (tx, rx) = channel();
        let work = move || {
            if let Some(state) = State::new(paint::colour_of(slot), label, signals, quiet) {
                state.run(rx);
            }
        };
        let thread = std::thread::Builder::new().name("overlay".into()).spawn(work).ok();
        Overlay { tx, thread }
    }

    fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn attach(&self, hwnd: HWND, unpin_at_rest: bool) {
        self.send(Cmd::Attach(hwnd.0 as isize, unpin_at_rest));
    }

    /// Glides to a point and lights up the element there. `detail` says what it is.
    pub fn point(&self, at: (i32, i32), doing: &str, detail: &str, around: Option<RECT>) {
        let hold = Duration::from_millis(380);
        self.send(Cmd::Move { at, doing: doing.into(), detail: detail.into(), around, hold });
    }

    /// The same, and waits until the pointer is there: what is done next then happens under it.
    pub fn reach(&self, at: (i32, i32), doing: &str, detail: &str, around: Option<RECT>) {
        self.point(at, doing, detail, around);
        let (tell, told) = channel();
        self.send(Cmd::Left(tell));
        std::thread::sleep(told.recv_timeout(Duration::from_millis(60)).unwrap_or_default());
    }

    /// Takes the light off the last element: it is no longer there.
    pub fn unlight(&self) {
        self.send(Cmd::Unlight);
    }

    /// Points something out to the user for a few seconds.
    pub fn show(&self, at: (i32, i32), detail: &str, around: RECT) {
        let hold = Duration::from_secs(6);
        self.send(Cmd::Move { at, doing: "look".into(), detail: detail.into(), around: Some(around), hold });
    }

    pub fn click(&self) {
        self.send(Cmd::Click);
    }

    pub fn say(&self, doing: &str) {
        self.send(Cmd::Say(doing.into()));
    }

    pub fn note(&self, text: &str) {
        self.send(Cmd::Note(text.into()));
    }

    /// Asks the user something about what is at a place. The answer comes with the signals.
    pub fn ask(&self, question: Question, around: RECT, patience: Duration) {
        self.send(Cmd::Ask(Some((question, around, patience))));
    }

    pub fn stop_asking(&self) {
        self.send(Cmd::Ask(None));
    }

    pub fn busy(&self, busy: bool) {
        self.send(Cmd::Busy(busy));
    }

    pub fn rest(&self) {
        self.send(Cmd::Rest);
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.send(Cmd::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

thread_local! {
    /// What can be pressed now, and where, counted from the top left corner of the badge's sheet.
    static KEYS: RefCell<Vec<(Key, RECT)>> = const { RefCell::new(Vec::new()) };
    static PRESSED: Cell<Option<Key>> = const { Cell::new(None) };
}

fn key_at(x: i32, y: i32) -> Option<Key> {
    KEYS.with_borrow(|keys| keys.iter().find(|(_, r)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|k| k.0))
}

/// The key under the user's mouse, on a sheet that nothing covers there.
fn key_under_cursor(sheet: HWND) -> Option<Key> {
    let ((x, y), r) = (win::cursor(), win::window_rect(sheet));
    key_at(x - r.left, y - r.top).filter(|_| win::has_cursor(sheet))
}

/// Tells where a key is, by its number, for programs that press them, like the tests.
const WHERE: u32 = WM_APP + 1;

unsafe extern "system" fn sheet_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONUP => {
            if let Some(key) = key_at(l.0 as i16 as i32, (l.0 >> 16) as i16 as i32) {
                PRESSED.set(Some(key));
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let shape = if key_under_cursor(hwnd).is_some() { IDC_HAND } else { IDC_ARROW };
            if let Ok(cursor) = LoadCursorW(None, shape) {
                SetCursor(Some(cursor));
            }
            LRESULT(1)
        }
        WHERE => {
            let place = KEYS.with_borrow(|keys| keys.iter().find(|(key, _)| *key as usize == w.0).map(|k| k.1));
            LRESULT(place.map_or(0, |r| ((r.top + r.bottom) / 2 * 65536 + (r.left + r.right) / 2) as isize))
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

/// A question on the screen.
struct Asked {
    question: Question,
    since: Instant,
    patience: Duration,
}

/// A picture on a sheet, at a place counted from the sheet's top left corner.
struct Sprite {
    picture: Pixmap,
    at: (i32, i32),
    alpha: u8,
}

impl Sprite {
    fn area(&self) -> RECT {
        let (x, y) = self.at;
        RECT { left: x, top: y, right: x + self.picture.width() as i32, bottom: y + self.picture.height() as i32 }
    }
}

/// The part of a sheet that must be drawn anew.
#[derive(Default)]
struct Dirty(Option<RECT>);

impl Dirty {
    fn add(&mut self, r: RECT) {
        self.0 = Some(self.0.map_or(r, |d| RECT {
            left: d.left.min(r.left),
            top: d.top.min(r.top),
            right: d.right.max(r.right),
            bottom: d.bottom.max(r.bottom),
        }));
    }

    /// Puts a sprite in the place of another.
    fn swap(&mut self, old: &mut Option<Sprite>, new: Option<Sprite>) {
        for sprite in [&*old, &new].into_iter().flatten() {
            self.add(sprite.area());
        }
        *old = new;
    }
}

/// A see-through window with the picture that Windows shows in it.
struct Sheet {
    hwnd: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    bits: *mut u8,
    size: (i32, i32),
    at: (i32, i32),
    alpha: u8,
    shown: bool,
}

impl Sheet {
    fn new(clickable: bool) -> Option<Sheet> {
        const CLASS: PCWSTR = w!("LazyDogSheet");
        let through = if clickable { WINDOW_EX_STYLE(0) } else { WS_EX_TRANSPARENT };
        let style = WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | through;
        unsafe {
            let module = GetModuleHandleW(None).ok()?;
            let class = WNDCLASSW { lpfnWndProc: Some(sheet_proc), hInstance: module.into(), lpszClassName: CLASS, ..Default::default() };
            RegisterClassW(&class);
            let hwnd = CreateWindowExW(style, CLASS, PCWSTR::null(), WS_POPUP, 0, 0, 1, 1, None, None, Some(module.into()), None).ok()?;
            let dc = CreateCompatibleDC(None);
            Some(Sheet { hwnd, dc, bitmap: HBITMAP::default(), bits: std::ptr::null_mut(), size: (0, 0), at: (0, 0), alpha: 0, shown: false })
        }
    }

    /// Lays the sheet over a part of the screen. Returns whether it must be drawn anew.
    fn cover(&mut self, x: i32, y: i32, w: i32, h: i32) -> bool {
        let fresh = (w, h) != self.size;
        if fresh {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top row first
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let Ok(bitmap) = (unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) }) else { return false };
            unsafe {
                SelectObject(self.dc, bitmap.into());
                let _ = DeleteObject(self.bitmap.into());
            }
            (self.bitmap, self.bits, self.size) = (bitmap, bits.cast(), (w, h));
        }
        if fresh || (x, y) != self.at {
            self.at = (x, y);
            let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSENDCHANGING;
            let _ = unsafe { SetWindowPos(self.hwnd, None, x, y, w, h, flags) };
        }
        fresh
    }

    /// Draws sprites, the lowest first, where the sheet is dirty, and shows the result.
    fn draw(&mut self, dirty: Dirty, sprites: &[&Sprite], alpha: u8) {
        if self.bits.is_null() || (dirty.0.is_none() && alpha == self.alpha && self.shown) {
            return;
        }
        let (w, h) = self.size;
        let d = dirty.0.unwrap_or_default();
        let area = RECT { left: d.left.clamp(0, w), top: d.top.clamp(0, h), right: d.right.clamp(0, w), bottom: d.bottom.clamp(0, h) };
        let pixels = unsafe { std::slice::from_raw_parts_mut(self.bits, (w * h * 4) as usize) };
        for y in area.top..area.bottom {
            pixels[((y * w + area.left) * 4) as usize..((y * w + area.right) * 4) as usize].fill(0);
        }
        for sprite in sprites {
            lay_over(pixels, w, &area, sprite);
        }
        self.alpha = alpha;
        let blend = BLENDFUNCTION { BlendOp: 0, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: 1 };
        let (size, from) = (SIZE { cx: w, cy: h }, POINT::default());
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: std::mem::size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            psize: &size,
            hdcSrc: self.dc,
            pptSrc: &from,
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: &area,
            ..Default::default()
        };
        unsafe {
            let _ = UpdateLayeredWindowIndirect(self.hwnd, &info);
            if !std::mem::replace(&mut self.shown, true) {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
    }

    fn hide(&mut self) {
        if std::mem::take(&mut self.shown) {
            let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        }
    }
}

impl Drop for Sheet {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bitmap.into());
        }
    }
}

/// Lays a sprite over the pixels of a sheet that is `w` wide, inside an area.
fn lay_over(pixels: &mut [u8], w: i32, area: &RECT, sprite: &Sprite) {
    let place = sprite.area();
    let (left, right) = (place.left.max(area.left), place.right.min(area.right));
    let (top, bottom) = (place.top.max(area.top), place.bottom.min(area.bottom));
    if left >= right || sprite.alpha == 0 {
        return;
    }
    let (data, strength) = (sprite.picture.data(), sprite.alpha as u32);
    for y in top..bottom {
        let from = (((y - place.top) * sprite.picture.width() as i32 + left - place.left) * 4) as usize;
        let to = ((y * w + left) * 4) as usize;
        let length = ((right - left) * 4) as usize;
        for (d, s) in pixels[to..to + length].chunks_exact_mut(4).zip(data[from..from + length].chunks_exact(4)) {
            if s[3] == 0 {
                continue;
            }
            let rest = 255 - s[3] as u32 * strength / 255;
            // The sheet keeps blue first, the picture red.
            for (channel, value) in d.iter_mut().zip([s[2], s[1], s[0], s[3]]) {
                *channel = (value as u32 * strength / 255 + *channel as u32 * rest / 255) as u8;
            }
        }
    }
}

/// A move of the pointer, along a slight curve. Places count from the window's top left
/// corner, so that everything follows the window.
struct Glide {
    from: (f32, f32),
    bend: (f32, f32),
    to: (f32, f32),
    start: Instant,
    length: f32,
}

impl Glide {
    fn new(from: (f32, f32), to: (f32, f32)) -> Glide {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let far = dx.hypot(dy);
        let lean = if dx * dy > 0.0 { 0.13 } else { -0.13 };
        let bend = ((from.0 + to.0) / 2.0 - dy * lean, (from.1 + to.1) / 2.0 + dx * lean);
        // The work waits for it: quick, and just slow enough for the eye to follow.
        let length = if far < 2.0 { 0.0 } else { (0.07 + far * 0.00017).min(0.24) };
        Glide { from, bend, to, start: Instant::now(), length }
    }

    fn done(&self) -> bool {
        self.start.elapsed().as_secs_f32() >= self.length
    }

    fn along(&self, t: f32) -> (f32, f32) {
        let mix = |a: f32, b: f32, c: f32| (1.0 - t).powi(2) * a + 2.0 * t * (1.0 - t) * b + t * t * c;
        (mix(self.from.0, self.bend.0, self.to.0), mix(self.from.1, self.bend.1, self.to.1))
    }

    fn now(&self) -> (f32, f32) {
        let t = (self.start.elapsed().as_secs_f32() / self.length).min(1.0);
        self.along(1.0 - (1.0 - t).powi(3))
    }
}

struct State {
    sheet: Sheet,
    badge: Sheet,
    // What lies on the sheet, from the lowest to the highest.
    frame: Option<Sprite>,
    trail: Option<Sprite>,
    spot: Option<Sprite>,
    pointer: Option<Sprite>,
    signals: Arc<Signals>,
    colour: Colour,
    label: String,
    target: Option<HWND>,
    unpin_at_rest: bool,
    /// Where the window was when last looked at, and where the real mouse was.
    seen: RECT,
    cursor: (i32, i32),
    under_cursor: bool,
    glide: Glide,
    trail_since: Option<Instant>,
    /// The element lit up: its place in the window, since when and for how long.
    lit: Option<(RECT, Instant, Duration)>,
    click_waits: bool,
    ripple: Option<Instant>,
    doing: String,
    detail: String,
    note: String,
    doing_since: Instant,
    /// The words on the pointer are no longer the ones drawn.
    reworded: bool,
    busy: bool,
    awake: bool,
    /// When the marks came, and when they were told to go.
    came: Option<Instant>,
    leaving: Option<Instant>,
    active: Instant,
    moved: Instant,
    badge_drawn: Option<Instant>,
    /// Shows nothing but questions.
    quiet: bool,
    asked: Option<Asked>,
    /// The key under the user's mouse.
    over: Option<Key>,
}

impl State {
    fn new(colour: Colour, label: String, signals: Arc<Signals>, quiet: bool) -> Option<State> {
        let now = Instant::now();
        Some(State {
            sheet: Sheet::new(false)?,
            badge: Sheet::new(true)?,
            frame: None,
            trail: None,
            spot: None,
            pointer: None,
            signals,
            colour,
            label,
            target: None,
            unpin_at_rest: false,
            seen: RECT::default(),
            cursor: win::cursor(),
            under_cursor: false,
            glide: Glide::new((0.0, 0.0), (0.0, 0.0)),
            trail_since: None,
            lit: None,
            click_waits: false,
            ripple: None,
            doing: String::new(),
            detail: String::new(),
            note: String::new(),
            doing_since: now,
            reworded: false,
            busy: false,
            awake: false,
            came: None,
            leaving: None,
            active: now,
            moved: now,
            badge_drawn: None,
            quiet,
            asked: None,
            over: None,
        })
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        let mut wait = Duration::from_millis(100);
        loop {
            let mut next = rx.recv_timeout(wait);
            while let Ok(cmd) = next {
                if matches!(cmd, Cmd::Quit) {
                    return self.unpin();
                }
                self.handle(cmd);
                next = rx.try_recv().map_err(|_| RecvTimeoutError::Timeout);
            }
            if next.is_err_and(|e| e == RecvTimeoutError::Disconnected) {
                return self.unpin();
            }
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            wait = self.tick();
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        self.active = Instant::now();
        self.badge_drawn = None;
        match cmd {
            Cmd::Attach(hwnd, unpin) => {
                let hwnd = HWND(hwnd as *mut _);
                if self.target != Some(hwnd) {
                    self.unpin();
                    self.hide();
                    self.target = Some(hwnd);
                    let r = win::window_rect(hwnd);
                    let middle = ((r.right - r.left) as f32 * 0.5, (r.bottom - r.top) as f32 * 0.45);
                    self.glide = Glide::new(middle, middle);
                }
                self.unpin_at_rest = unpin;
                (self.awake, self.leaving) = (true, None);
            }
            Cmd::Move { at, doing, detail, around, hold } => {
                let Some(target) = self.target else { return };
                let r = win::window_rect(target);
                let to = ((at.0 - r.left) as f32, (at.1 - r.top) as f32);
                self.glide = Glide::new(self.glide.now(), to);
                self.trail_since = (self.glide.length > 0.09).then(Instant::now);
                self.lit = around.map(|a| {
                    let place = RECT { left: a.left - r.left, top: a.top - r.top, right: a.right - r.left, bottom: a.bottom - r.top };
                    (place, Instant::now(), hold)
                });
                // Their next pictures are new ones.
                let mut dirty = Dirty::default();
                dirty.swap(&mut self.trail, None);
                dirty.swap(&mut self.spot, None);
                if dirty.0.is_some() {
                    self.redraw(dirty, self.sheet.alpha);
                }
                self.say(doing);
                self.detail = detail;
            }
            Cmd::Left(tell) => {
                let shows = self.awake && !self.quiet;
                let left = self.glide.length - self.glide.start.elapsed().as_secs_f32();
                let _ = tell.send(Duration::from_secs_f32(if shows { left.max(0.0) } else { 0.0 }));
            }
            Cmd::Click => {
                if self.glide.done() {
                    self.ripple = Some(Instant::now());
                } else {
                    self.click_waits = true;
                }
                // A click often takes away what it was on.
                self.dim_after(Duration::from_millis(60));
            }
            Cmd::Unlight => self.dim_after(Duration::ZERO),
            Cmd::Say(doing) => {
                self.detail.clear();
                self.say(doing);
            }
            Cmd::Note(text) => self.note = text,
            Cmd::Ask(None) => {
                self.asked = None;
                self.lit = None;
            }
            Cmd::Ask(Some((question, around, patience))) => {
                let at = ((around.left + around.right) / 2, (around.top + around.bottom) / 2);
                self.handle(Cmd::Move { at, doing: "asks".into(), detail: String::new(), around: Some(around), hold: patience });
                self.asked = Some(Asked { question, since: Instant::now(), patience });
                PRESSED.set(None);
            }
            Cmd::Busy(busy) => self.busy = busy,
            Cmd::Rest => self.rest(),
            Cmd::Quit => {}
        }
    }

    /// Lets the light on the element fade once this has passed, if it would stay longer.
    fn dim_after(&mut self, wait: Duration) {
        if let Some((_, since, hold)) = &mut self.lit {
            *hold = (*hold).min(since.elapsed() + wait);
        }
    }

    /// Writes on the pointer what it does, such as "Click".
    fn say(&mut self, doing: String) {
        let mut letters = doing.chars();
        let doing: String = letters.next().into_iter().flat_map(char::to_uppercase).chain(letters).collect();
        self.reworded |= doing != self.doing;
        self.doing = doing;
        self.doing_since = Instant::now();
    }

    fn hide(&mut self) {
        self.sheet.hide();
        self.badge.hide();
        (self.came, self.leaving, self.seen) = (None, None, RECT::default());
        (self.trail_since, self.lit, self.ripple) = (None, None, None);
        KEYS.take();
    }

    /// Does what the key that the user pressed says.
    fn pressed(&mut self, key: Key) {
        // Nobody reads a card that fast: that click was meant for what was there before.
        let is_answer = self.asked.as_ref().is_some_and(|a| a.since.elapsed() > Duration::from_millis(350));
        match key {
            Key::Stop => {
                self.signals.stop.store(true, Ordering::Relaxed);
                self.note = "stopping".into();
            }
            Key::Shield => {
                ASKS.fetch_not(Ordering::Relaxed);
            }
            Key::Allow | Key::No | Key::Always if is_answer => {
                if key == Key::Always {
                    ASKS.store(false, Ordering::Relaxed);
                }
                *self.signals.answer.lock().unwrap() = Some(key != Key::No);
                self.asked = None;
                self.lit = None;
            }
            _ => {}
        }
        self.badge_drawn = None;
    }

    /// Lets the marks fade away until the next attach.
    fn rest(&mut self) {
        self.note.clear();
        self.unpin();
        self.awake = false;
        self.leaving = self.came.map(|_| Instant::now());
    }

    /// The work rests: a window that was kept on top may be covered again.
    fn unpin(&mut self) {
        if let Some(target) = self.target.filter(|t| self.unpin_at_rest && win::is_open(*t)) {
            win::place(target, None, Some(HWND_NOTOPMOST));
        }
    }

    /// Draws what changed and says how long the next wait may be.
    fn tick(&mut self) -> Duration {
        let idle = Duration::from_millis(120);
        let Some(target) = self.target else { return idle };
        if !win::is_open(target) {
            self.hide();
            self.target = None;
            return idle;
        }
        if self.awake && !self.busy && self.active.elapsed() >= REST_AFTER {
            self.rest();
        }
        let gone = self.leaving.is_none_or(|t| t.elapsed().as_secs_f32() >= FADE);
        let r = win::window_rect(target);
        let silent = self.quiet && self.asked.is_none();
        // The marks have no button in the taskbar, so Windows shows them on every desktop.
        let away = win::absence(target);
        if away.is_some() {
            *self.signals.away.lock().unwrap() = away;
        }
        if (!self.awake && gone) || silent || away.is_some() || win::is_minimized(target) || !win::is_shown(target) {
            self.hide();
            return idle;
        }
        if let Some(key) = PRESSED.take() {
            self.pressed(key);
        }
        let (cursor, over) = (win::cursor(), win::has_cursor(target));
        let was_over = std::mem::replace(&mut self.under_cursor, over);
        let moved = cursor != std::mem::replace(&mut self.cursor, cursor);
        if over != was_over || (over && moved) {
            self.signals.real_mouse.store(true, Ordering::Relaxed);
        }

        let scale = win::scale_of(target);
        let came = *self.came.get_or_insert_with(Instant::now);
        let grown = (came.elapsed().as_secs_f32() / FADE).min(1.0);
        let left = self.leaving.map_or(1.0, |t| 1.0 - (t.elapsed().as_secs_f32() / FADE).min(1.0));
        let alpha = (grown * left * 255.0) as u8;
        if !same_rect(&r, &self.seen) {
            self.moved = Instant::now();
            self.badge_drawn = None;
            self.seen = r;
        }

        let mut dirty = Dirty::default();
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if self.sheet.cover(r.left, r.top, w, h) || self.frame.is_none() {
            let maximized = unsafe { IsZoomed(target).as_bool() };
            let picture = paint::frame(self.colour, w, h, scale, maximized);
            dirty.swap(&mut self.frame, picture.map(|picture| Sprite { picture, at: (0, 0), alpha: 255 }));
        }
        if self.glide.done() && std::mem::take(&mut self.click_waits) {
            self.ripple = Some(Instant::now());
        }
        self.trail_sprite(scale, &mut dirty);
        self.spot_sprite((w, h), scale, &mut dirty);
        self.pointer_sprite(scale, &mut dirty);
        self.redraw(dirty, alpha);
        self.draw_badge(&r, scale, alpha);
        self.keep_above(target);

        let moving = !self.glide.done() || self.ripple.is_some() || self.trail.is_some() || self.spot.is_some();
        if moving || alpha < 255 {
            Duration::from_millis(7)
        } else if self.moved.elapsed() < Duration::from_millis(1500) || self.asked.is_some() || self.over.is_some() {
            Duration::from_millis(12)
        } else {
            Duration::from_millis(60)
        }
    }

    fn redraw(&mut self, dirty: Dirty, alpha: u8) {
        let sprites: Vec<&Sprite> = [&self.frame, &self.trail, &self.spot, &self.pointer].into_iter().flatten().collect();
        self.sheet.draw(dirty, &sprites, alpha);
    }

    /// A comet's tail behind the pointer: drawn once, then only its strength changes.
    fn trail_sprite(&mut self, scale: f32, dirty: &mut Dirty) {
        let t = self.trail_since.map_or(1.0, |s| s.elapsed().as_secs_f32() / (self.glide.length + 0.28));
        if t >= 1.0 {
            self.trail_since = None;
            if self.trail.is_some() {
                dirty.swap(&mut self.trail, None);
            }
            return;
        }
        if self.trail.is_none() {
            let points: Vec<_> = (0..=26).map(|i| self.glide.along(i as f32 / 26.0)).collect();
            self.trail = paint::trail(&points, self.colour, scale).map(|(picture, at)| Sprite { picture, at, alpha: 0 });
        }
        if let Some(trail) = &mut self.trail {
            trail.alpha = ((t * 4.0).min(1.0) * (1.0 - t) * 255.0) as u8;
            dirty.add(trail.area());
        }
    }

    /// Lights up the element that is being worked on.
    fn spot_sprite(&mut self, (w, h): (i32, i32), scale: f32, dirty: &mut Dirty) {
        let over = self.lit.is_none_or(|(_, start, hold)| start.elapsed().as_secs_f32() >= hold.as_secs_f32() + FADE);
        if over {
            self.lit = None;
            if self.spot.is_some() {
                dirty.swap(&mut self.spot, None);
            }
            return;
        }
        let Some((place, start, hold)) = self.lit else { return };
        if self.spot.is_none() {
            let pad = (9.0 * scale) as i32;
            // Kept inside the window: a long article reaches far beyond it.
            let (left, top) = (place.left.max(pad), place.top.max(pad));
            let (right, bottom) = (place.right.min(w - pad), place.bottom.min(h - pad));
            if right > left && bottom > top {
                let picture = paint::spot(self.colour, right - left, bottom - top, pad, scale);
                self.spot = picture.map(|picture| Sprite { picture, at: (left - pad, top - pad), alpha: 0 });
            }
        }
        if let Some(spot) = &mut self.spot {
            let (t, hold) = (start.elapsed().as_secs_f32(), hold.as_secs_f32());
            let fades = (t / 0.09).min(1.0) * (1.0 - ((t - hold) / FADE).clamp(0.0, 1.0));
            let pulse = if hold > 1.0 { 0.8 + 0.2 * (t * 5.0).cos() } else { 1.0 };
            let alpha = (fades * pulse * 255.0) as u8;
            if std::mem::replace(&mut spot.alpha, alpha) != alpha {
                dirty.add(spot.area());
            }
        }
    }

    fn pointer_sprite(&mut self, scale: f32, dirty: &mut Dirty) {
        if !self.doing.is_empty() && self.doing_since.elapsed() > Duration::from_millis(1600) {
            self.doing.clear();
            self.reworded = true;
        }
        let ripple = self.ripple.map(|t| t.elapsed().as_secs_f32() / RIPPLE).filter(|t| *t < 1.0);
        let ended = ripple.is_none() && self.ripple.take().is_some();
        let pad = (32.0 * scale) as i32;
        let (x, y) = self.glide.now();
        let at = (x.round() as i32 - pad, y.round() as i32 - pad);
        if self.pointer.is_none() || self.reworded || ended || ripple.is_some() {
            self.reworded = false;
            let text = if self.doing.is_empty() { self.label.clone() } else { format!("{} · {}", self.label, self.doing) };
            let picture = paint::pointer(self.colour, &text, scale, pad as f32, ripple);
            dirty.swap(&mut self.pointer, picture.map(|picture| Sprite { picture, at, alpha: 255 }));
        } else if let Some(pointer) = self.pointer.as_mut().filter(|p| p.at != at) {
            dirty.add(pointer.area());
            pointer.at = at;
            dirty.add(pointer.area());
        }
    }

    /// Who is at work, on what, and the button that stops it, or the card with a question. The
    /// sheet keeps one size, and what is drawn stands in the middle of its lower edge.
    fn draw_badge(&mut self, r: &RECT, scale: f32, alpha: u8) {
        const ARRIVES: f32 = 0.22;
        let over = key_under_cursor(self.badge.hwnd);
        let changed = std::mem::replace(&mut self.over, over) != over;
        let arrives = self.asked.as_ref().map_or(1.0, |a| (a.since.elapsed().as_secs_f32() / ARRIVES).min(1.0));
        let due = changed || arrives < 1.0 || self.badge_drawn.is_none_or(|t| t.elapsed() > Duration::from_millis(66));
        if !due && self.badge.alpha == alpha {
            return;
        }
        self.badge_drawn = Some(Instant::now());
        let asks = ASKS.load(Ordering::Relaxed);
        let text = if !self.note.is_empty() {
            self.note.clone()
        } else if !self.busy {
            "Thinking".into()
        } else if self.doing.is_empty() && self.detail.is_empty() {
            "Working".into()
        } else {
            format!("{} {}", self.doing, self.detail)
        };
        let w = (r.right - r.left - (40.0 * scale) as i32).min((620.0 * scale) as i32);
        let pace = if self.busy { 4.5 } else { 2.2 };
        let beat = 0.5 + 0.5 * (self.active.elapsed().as_secs_f32() * pace).cos();
        let look = Look { colour: self.colour, label: &self.label, over, beat, widest: w as f32, scale };
        let drawn = match &self.asked {
            Some(a) => paint::card(&look, &a.question, 1.0 - a.since.elapsed().as_secs_f32() / a.patience.as_secs_f32()),
            None => paint::badge(&look, &text, asks),
        };
        let Some((picture, keys)) = drawn else { return };
        let h = (ROOM * scale) as i32;
        self.badge.cover((r.left + r.right - w) / 2, r.bottom - h - (12.0 * scale) as i32, w, h);
        // The card rises into its place.
        let eased = 1.0 - (1.0 - arrives).powi(3);
        let at = ((w - picture.width() as i32) / 2, h - picture.height() as i32 + ((1.0 - eased) * 26.0 * scale) as i32);
        let place = |p: paint::Place| RECT { left: p.0 as i32 + at.0, top: p.1 as i32 + at.1, right: p.2 as i32 + at.0, bottom: p.3 as i32 + at.1 };
        KEYS.set(keys.into_iter().map(|(key, p)| (key, place(p))).collect());
        let mut sprites = vec![Sprite { picture, at, alpha: (eased * 255.0) as u8 }];
        if over == Some(Key::Shield) {
            let text = if asks { "Asks you before it buys or deletes. Click to turn that off" } else { "Buys and deletes without asking you. Click to be asked again" };
            sprites.extend(paint::hint(self.colour, text, scale).map(|picture| {
                let at = ((w - picture.width() as i32) / 2, at.1 - picture.height() as i32 + (6.0 * scale) as i32);
                Sprite { picture, at, alpha: 255 }
            }));
        }
        let everything = Dirty(Some(RECT { left: 0, top: 0, right: w, bottom: h }));
        self.badge.draw(everything, &sprites.iter().collect::<Vec<_>>(), alpha);
    }

    /// Keeps the sheets right above the window, the badge on top.
    fn keep_above(&self, target: HWND) {
        let ours = [self.sheet.hwnd, self.badge.hwnd];
        unsafe {
            let below = |h: HWND| GetWindow(h, GW_HWNDNEXT).ok();
            if below(ours[1]) == Some(ours[0]) && below(ours[0]) == Some(target) {
                return;
            }
            let mut above = GetWindow(target, GW_HWNDPREV).ok();
            while let Some(h) = above.filter(|h| ours.contains(h)) {
                above = GetWindow(h, GW_HWNDPREV).ok();
            }
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOSENDCHANGING;
            for h in ours {
                if win::is_on_top(h) && !win::is_on_top(target) {
                    let _ = SetWindowPos(h, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
                }
                let after = above.unwrap_or(if win::is_on_top(target) { HWND_TOPMOST } else { HWND_TOP });
                let _ = SetWindowPos(h, Some(after), 0, 0, 0, 0, flags);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sprites_are_laid_over_inside_the_area_only() {
        let mut picture = Pixmap::new(4, 4).unwrap();
        picture.data_mut().chunks_exact_mut(4).for_each(|p| p.copy_from_slice(&[200, 100, 50, 255]));
        let sprite = Sprite { picture, at: (2, 2), alpha: 255 };
        let mut pixels = vec![0u8; 8 * 8 * 4];
        lay_over(&mut pixels, 8, &RECT { left: 0, top: 0, right: 4, bottom: 8 }, &sprite);
        let at = |x: usize, y: usize| &pixels[(y * 8 + x) * 4..(y * 8 + x) * 4 + 4];
        assert_eq!(at(3, 3), [50, 100, 200, 255]);
        assert_eq!(at(4, 3), [0, 0, 0, 0]);
        assert_eq!(at(1, 3), [0, 0, 0, 0]);
    }

    #[test]
    fn what_is_dirty_grows_to_hold_both_places() {
        let mut dirty = Dirty::default();
        dirty.add(RECT { left: 10, top: 10, right: 20, bottom: 20 });
        dirty.add(RECT { left: 0, top: 15, right: 12, bottom: 40 });
        assert!(same_rect(&dirty.0.unwrap(), &RECT { left: 0, top: 10, right: 20, bottom: 40 }));
    }
}
