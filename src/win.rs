//! The Win32 side: finding Firefox windows, opening pages, posting input and taking pictures.
//!
//! Input is *posted* to Firefox's own message queue. Firefox turns it into ordinary trusted
//! events, while the user's real mouse, keyboard and foreground window are left alone.

use std::cell::Cell;
use std::path::Path;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::{w, BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Memory::{CreateFileMappingW, MapViewOfFile, FILE_MAP_ALL_ACCESS, PAGE_READWRITE};
use windows::Win32::System::RemoteDesktop::*;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::drag;

pub type Result<T> = std::result::Result<T, String>;

/// Firefox and the browsers built on it that keep its window class.
const BROWSERS: &[&str] = &[
    "firefox.exe", "zen.exe", "librewolf.exe", "waterfox.exe", "floorp.exe", "mullvadbrowser.exe",
];
const BROWSER_WINDOW: &str = "MozillaWindowClass";

#[derive(Clone, Debug)]
pub struct Window {
    pub hwnd: HWND,
    pub title: String,
    pub pid: u32,
}

/// One running Firefox. Each profile runs as its own process.
#[derive(Clone, Debug)]
pub struct Profile {
    pub pid: u32,
    pub name: String,
    /// The hidden window through which Firefox accepts links from other programs.
    pub remote: HWND,
}

pub fn text_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n as usize])
}

pub fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n as usize])
}

pub fn pid_of(hwnd: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

fn exe_of(pid: u32) -> Option<String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        ok.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// The processes that a Firefox started: its pages run in them.
fn processes_below(parent: u32) -> Vec<Handle> {
    let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let Ok(all) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }).map(Handle) else { return Vec::new() };
    let mut below = Vec::new();
    let mut found = unsafe { Process32FirstW(all.0, &mut entry) };
    while found.is_ok() {
        if entry.th32ParentProcessID == parent {
            below.extend(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, entry.th32ProcessID) }.map(Handle));
        }
        found = unsafe { Process32NextW(all.0, &mut entry) };
    }
    below
}

/// How long a process has kept the processor busy so far, in milliseconds.
fn worked(process: &Handle) -> u64 {
    let [mut from, mut to, mut kernel, mut user] = [FILETIME::default(); 4];
    let _ = unsafe { GetProcessTimes(process.0, &mut from, &mut to, &mut kernel, &mut user) };
    let ticks = |t: FILETIME| (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64;
    (ticks(kernel) + ticks(user)) / 10_000
}

/// Waits until no page of a Firefox works hard any more, as one does while its scripts start.
pub fn wait_for_rest(hwnd: HWND, at_most: Duration) {
    let pages = processes_below(pid_of(hwnd));
    let all = || pages.iter().map(worked).collect::<Vec<u64>>();
    let (start, mut before, mut quiet) = (Instant::now(), all(), 0);
    while quiet < 2 && start.elapsed() < at_most {
        std::thread::sleep(Duration::from_millis(50));
        let now = all();
        // Windows counts in steps of about 16 ms.
        let is_busy = before.iter().zip(&now).any(|(before, now)| now - before > 24);
        quiet = if is_busy { 0 } else { quiet + 1 };
        before = now;
    }
}

/// How much the pages of a Firefox work from some moment on.
pub struct Toil {
    pub since: Instant,
    pages: Vec<(Handle, u64)>,
}

impl Toil {
    pub fn from_now(hwnd: HWND) -> Toil {
        let pages = processes_below(pid_of(hwnd)).into_iter().map(|p| { let so_far = worked(&p); (p, so_far) }).collect();
        Toil { since: Instant::now(), pages }
    }

    /// The processes that kept a processor busy for that many hundredths of the time. A page that is
    /// stuck in a script does so for nearly all of it. Windows counts in steps of about 16 ms.
    pub fn busy(&self, share: u64) -> Vec<u32> {
        let part = self.since.elapsed().as_millis() as u64 * share / 100;
        let is_busy = |(page, so_far): &&(Handle, u64)| part > 30 && worked(page) - so_far + 16 > part;
        self.pages.iter().filter(is_busy).map(|(page, _)| unsafe { GetProcessId(page.0) }).collect()
    }
}

/// The user's own browser, never one that an automation tool started.
/// `LAZYDOG_EXE` narrows it to programs whose path contains a text.
fn is_browser(pid: u32) -> bool {
    let Some(exe) = exe_of(pid) else { return false };
    let exe = exe.to_lowercase();
    if let Ok(only) = std::env::var("LAZYDOG_EXE") {
        if !only.is_empty() {
            return exe.contains(&only.to_lowercase().replace('/', "\\"));
        }
    }
    let name = Path::new(&exe).file_name().and_then(|n| n.to_str()).unwrap_or("");
    BROWSERS.contains(&name) && !exe.contains("ms-playwright")
}

unsafe extern "system" fn collect(hwnd: HWND, into: LPARAM) -> BOOL {
    (*(into.0 as *mut Vec<HWND>)).push(hwnd);
    true.into()
}

fn top_level() -> Vec<HWND> {
    let mut all: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut all as *mut _ as isize));
    }
    all
}

/// Open browser windows, the most recently used first.
pub fn windows() -> Vec<Window> {
    top_level()
        .into_iter()
        .filter(|&h| unsafe { IsWindowVisible(h).as_bool() } && class_of(h) == BROWSER_WINDOW)
        .map(|hwnd| Window { hwnd, title: text_of(hwnd), pid: pid_of(hwnd) })
        .filter(|w| !w.title.is_empty() && is_browser(w.pid))
        .collect()
}

/// All windows of the Firefox that a window belongs to.
pub fn windows_beside(hwnd: HWND) -> Vec<HWND> {
    let pid = pid_of(hwnd);
    windows().into_iter().filter(|w| w.pid == pid).map(|w| w.hwnd).collect()
}

pub fn is_open(hwnd: HWND) -> bool {
    unsafe { IsWindow(Some(hwnd)).as_bool() }
}

/// Every running browser profile that accepts links.
pub fn profiles() -> Vec<Profile> {
    top_level()
        .into_iter()
        .filter_map(|remote| {
            let class = class_of(remote);
            let inner = class.strip_suffix("_RemoteWindow")?;
            let pid = pid_of(remote);
            if !is_browser(pid) {
                return None;
            }
            // "Mozilla_firefox_C:\...\Profiles\abcd1234.work"
            let folder = inner.rsplit(['\\', '/']).next().unwrap_or(inner);
            let name = match folder.split_once('.') {
                Some((salt, name)) if salt.len() == 8 && !name.is_empty() => name,
                _ => folder,
            };
            Some(Profile { pid, name: name.to_string(), remote })
        })
        .collect()
}

/// Only plain web addresses may reach Firefox's command line.
pub fn clean_url(url: &str) -> Result<String> {
    let url = url.trim();
    let lower = url.to_lowercase();
    let with_scheme = if ["http://", "https://", "file:///", "about:"].iter().any(|s| lower.starts_with(s)) {
        url.to_string()
    } else if url.contains("://") || ["javascript:", "data:", "chrome:", "resource:"].iter().any(|s| lower.starts_with(s)) {
        return Err(format!("only http, https, file and about addresses can be opened, not {url:?}"));
    } else if lower.starts_with("localhost") || lower.starts_with("127.") {
        format!("http://{url}")
    } else {
        format!("https://{url}")
    };
    // Firefox would search the web for anything that is no address.
    let web = with_scheme.split_once("://").filter(|_| with_scheme.to_lowercase().starts_with("http"));
    let host = web.map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or_default());
    if host.is_some_and(|h| h.is_empty() || h.contains(char::is_whitespace)) {
        return Err(format!("{url:?} is no address: it takes one like \"example.com/page\""));
    }
    let mut out = String::with_capacity(with_scheme.len());
    for c in with_scheme.chars() {
        match c {
            '"' => out.push_str("%22"),
            '\\' => out.push_str("%5C"),
            c if c.is_whitespace() => out.push_str("%20"),
            c if c.is_control() => return Err("the address holds a control character".into()),
            c => out.push(c),
        }
    }
    Ok(out)
}

/// Hands Firefox a link the way another program would. No process is started, so no pending
/// update is applied and no window is brought forward. Returns the window Firefox opened it in.
pub fn hand_over(profile: &Profile, flag: &str, url: &str) -> Result<Option<HWND>> {
    let line = format!("firefox {flag} {}\0C:\\\0", clean_url(url)?);
    let mut data: Vec<u16> = line.encode_utf16().collect();
    let message = COPYDATASTRUCT {
        dwData: 2, // a command line and a working folder, in UTF-16
        cbData: (data.len() * 2) as u32,
        lpData: data.as_mut_ptr().cast(),
    };
    let mut answer = 0usize;
    let sent = unsafe {
        SendMessageTimeoutW(
            profile.remote, WM_COPYDATA, WPARAM(0), LPARAM(&message as *const _ as isize),
            SMTO_ABORTIFHUNG, 8000, Some(&mut answer),
        )
    };
    if sent.0 == 0 {
        return Err("Firefox did not answer. It may be busy, or waiting to restart after an update".into());
    }
    let hwnd = HWND(answer as *mut _);
    Ok((answer > 1 && is_open(hwnd)).then_some(hwnd))
}

pub fn window_rect(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        // Without the invisible resize border that GetWindowRect includes.
        let size = std::mem::size_of::<RECT>() as u32;
        if DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut r as *mut RECT).cast(), size).is_err() {
            let _ = GetWindowRect(hwnd, &mut r);
        }
    }
    r
}

/// Whether a page shows full screen in a window: that has no edges then.
pub fn fills_screen(hwnd: HWND) -> bool {
    let mut screen = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    let known = unsafe { GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut screen) }.as_bool();
    let has_edges = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32 & WS_THICKFRAME.0 != 0;
    known && !has_edges && window_rect(hwnd) == screen.rcMonitor
}

pub fn scale_of(hwnd: HWND) -> f32 {
    (unsafe { GetDpiForWindow(hwnd) }.max(96)) as f32 / 96.0
}

pub fn is_minimized(hwnd: HWND) -> bool {
    unsafe { IsIconic(hwnd).as_bool() }
}

/// Why Windows keeps a window off the screen, or 0 when it does not.
fn cloak_of(hwnd: HWND) -> u32 {
    let mut cloak = 0u32;
    unsafe {
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&mut cloak as *mut u32).cast(), 4);
    }
    cloak
}

fn is_cloaked(hwnd: HWND) -> bool {
    cloak_of(hwnd) != 0
}

/// Why the user cannot see a window, whatever lies over it. Firefox puts its page to sleep then.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Absence {
    /// They are on another desktop of Windows.
    Elsewhere,
    /// The screen is locked.
    Locked,
}

pub fn absence(hwnd: HWND) -> Option<Absence> {
    if cloak_of(hwnd) & DWM_CLOAKED_SHELL != 0 { Some(Absence::Elsewhere) } else { is_locked().then_some(Absence::Locked) }
}

fn is_locked() -> bool {
    let (mut info, mut size) = (PWSTR::null(), 0);
    unsafe {
        if WTSQuerySessionInformationW(None, WTS_CURRENT_SESSION, WTSSessionInfoEx, &mut info, &mut size).is_err() {
            return false;
        }
        let flags = (*info.0.cast::<WTSINFOEXW>()).Data.WTSInfoExLevel1.SessionFlags;
        WTSFreeMemory(info.0.cast());
        flags == WTS_SESSIONSTATE_LOCK as i32
    }
}

/// Whether nothing of the window can be seen. Firefox stops painting it then, unless some of what
/// covers it are windows of agents.
pub fn is_hidden(hwnd: HWND) -> bool {
    if is_minimized(hwnd) || is_cloaked(hwnd) {
        return true;
    }
    unsafe {
        let r = window_rect(hwnd);
        let screen = CreateRectRgn(
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN) + GetSystemMetrics(SM_CYVIRTUALSCREEN),
        );
        let left = CreateRectRgn(r.left, r.top, r.right, r.bottom);
        let mut kind = CombineRgn(Some(left), Some(left), Some(screen), RGN_AND);
        let mut above = GetWindow(hwnd, GW_HWNDPREV);
        while let Ok(w) = above {
            let style = GetWindowLongW(w, GWL_EXSTYLE) as u32;
            // An agent's window is see-through too, but not for the eye, see `unveil`.
            let is_solid = style & WS_EX_LAYERED.0 == 0 || !GetPropW(w, MARK).is_invalid();
            if IsWindowVisible(w).as_bool() && !IsIconic(w).as_bool() && style & WS_EX_TRANSPARENT.0 == 0 && is_solid && !is_cloaked(w) {
                let o = window_rect(w);
                let cover = CreateRectRgn(o.left, o.top, o.right, o.bottom);
                kind = CombineRgn(Some(left), Some(left), Some(cover), RGN_DIFF);
                let _ = DeleteObject(cover.into());
                if kind == NULLREGION {
                    break;
                }
            }
            above = GetWindow(w, GW_HWNDPREV);
        }
        let _ = DeleteObject(left.into());
        let _ = DeleteObject(screen.into());
        kind == NULLREGION
    }
}

/// Moves and resizes a window, or changes what it sits on top of, without giving it the focus.
/// The place is the visible one, as `window_rect` reports it.
pub fn place(hwnd: HWND, rect: Option<(i32, i32, i32, i32)>, over: Option<HWND>) {
    let mut flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER;
    let (x, y, w, h) = match rect {
        Some((x, y, w, h)) => {
            // Firefox paints a strip above a window that is made smaller while still maximised.
            if unsafe { IsZoomed(hwnd) }.as_bool() {
                Home { normal: RECT { left: x, top: y, right: x + w, bottom: y + h }, maximized: false }.apply(hwnd, SW_SHOWNOACTIVATE);
            }
            // Windows counts an invisible resize border as part of the window.
            let (seen, mut whole) = (window_rect(hwnd), RECT::default());
            let _ = unsafe { GetWindowRect(hwnd, &mut whole) };
            let (left, top) = (seen.left - whole.left, seen.top - whole.top);
            (x - left, y - top, w + left + whole.right - seen.right, h + top + whole.bottom - seen.bottom)
        }
        None => {
            // Without waiting: Firefox does not answer in the middle of a drag.
            flags |= SWP_NOMOVE | SWP_NOSIZE | SWP_ASYNCWINDOWPOS;
            (0, 0, 0, 0)
        }
    };
    if over.is_none() {
        flags |= SWP_NOZORDER;
    }
    let _still = (over != Some(HWND_NOTOPMOST)).then(keep_order);
    unsafe {
        let _ = SetWindowPos(hwnd, over, x, y, w, h, flags);
    }
}

/// Keeps the windows of agents above each other as they are, in every Firefox, while something is
/// on its way to a point of the screen.
fn keep_order() -> Option<Lock> {
    Lock::take("order", Duration::from_secs(5))
}

pub fn is_on_top(hwnd: HWND) -> bool {
    unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 }
}

/// Lifts a window above the others without giving it the focus.
pub fn raise(hwnd: HWND, stay_on_top: bool) {
    place(hwnd, None, Some(HWND_TOPMOST));
    if !stay_on_top {
        place(hwnd, None, Some(HWND_NOTOPMOST));
    }
}

/// Whether the user is in a full screen game, film or presentation, which nothing may cover.
pub fn is_presenting() -> bool {
    unsafe { SHQueryUserNotificationState() }
        .is_ok_and(|s| [QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN, QUNS_PRESENTATION_MODE].contains(&s))
}

pub fn unminimize(hwnd: HWND) {
    if is_minimized(hwnd) {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }
}

pub fn is_shown(hwnd: HWND) -> bool {
    unsafe { IsWindowVisible(hwnd) }.as_bool()
}

/// The place of a window that Firefox opens the user's next window with. Firefox remembers it
/// from whatever window changed last, so it is noted on Claude's window before that is moved, and
/// given back when it closes.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Home {
    normal: RECT,
    maximized: bool,
}

impl Home {
    const LABELS: [PCWSTR; 2] = [w!("lazydog-home-1"), w!("lazydog-home-2")];

    fn pack(self) -> [u64; 2] {
        let two = |a: i32, b: i32| (a as u32 as u64) << 32 | b as u32 as u64;
        let r = self.normal;
        [two(r.left, r.top), two(r.right, r.bottom << 1 | self.maximized as i32)]
    }

    fn unpack([from, to]: [u64; 2]) -> Option<Home> {
        let (high, low) = (|v: u64| (v >> 32) as u32 as i32, |v: u64| v as u32 as i32);
        let normal = RECT { left: high(from), top: low(from), right: high(to), bottom: low(to) >> 1 };
        (to != 0).then_some(Home { normal, maximized: to & 1 == 1 })
    }

    fn noted_on(hwnd: HWND) -> Option<Home> {
        Home::unpack(Home::LABELS.map(|label| unsafe { GetPropW(hwnd, label) }.0 as u64))
    }

    fn of(hwnd: HWND) -> Home {
        let mut now = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        let _ = unsafe { GetWindowPlacement(hwnd, &mut now) };
        Home { normal: now.rcNormalPosition, maximized: unsafe { IsZoomed(hwnd) }.as_bool() }
    }

    /// Puts a window there. A maximised place is only noted as such, so that a hidden window
    /// stays hidden.
    fn apply(self, hwnd: HWND, show: SHOW_WINDOW_CMD) {
        let length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        let place = WINDOWPLACEMENT { length, showCmd: show.0 as u32, rcNormalPosition: self.normal, ..Default::default() };
        unsafe {
            let _ = SetWindowPlacement(hwnd, &place);
            if self.maximized {
                SetWindowLongW(hwnd, GWL_STYLE, GetWindowLongW(hwnd, GWL_STYLE) | WS_MAXIMIZE.0 as i32);
                let flags = SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
                let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, flags);
            }
        }
    }
}

/// Notes the place that Firefox gave a new window. While another agent's window is open, that is
/// the place of that one, which carries the user's.
pub fn note_home(hwnd: HWND) {
    let beside = windows().into_iter().filter(|w| w.hwnd != hwnd && pid_of(w.hwnd) == pid_of(hwnd));
    let home = beside.filter_map(|w| Home::noted_on(w.hwnd)).next().unwrap_or_else(|| Home::of(hwnd));
    for (label, half) in Home::LABELS.into_iter().zip(home.pack()) {
        let _ = unsafe { SetPropW(hwnd, label, Some(HANDLE(half as *mut _))) };
    }
}

/// Closes a window, after whatever another agent is in the middle of. A page can keep it open,
/// with a question to the user.
pub fn close(hwnd: HWND) {
    let _turn = Turn::take(hwnd);
    let (home, r) = (Home::noted_on(hwnd), window_rect(hwnd));
    if let Some(home) = home {
        let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
        home.apply(hwnd, SW_HIDE);
    }
    let _ = queue(hwnd, WM_CLOSE, 0, 0);
    let end = Instant::now() + Duration::from_millis(600);
    while is_open(hwnd) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    if home.is_some() && is_open(hwnd) {
        let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        place(hwnd, Some((r.left, r.top, r.right - r.left, r.bottom - r.top)), None);
    }
}

/// The part of the main monitor that the taskbar leaves free.
pub fn work_area() -> RECT {
    let mut r = RECT::default();
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some((&mut r as *mut RECT).cast()), Default::default());
    }
    r
}

/// The tick of the last input that came from `give_back`, and that of the user's before it. It
/// lies in memory that all running servers share, so that none takes it for the user's.
fn own_input() -> &'static AtomicU64 {
    static ALONE: AtomicU64 = AtomicU64::new(0);
    static SHARED: OnceLock<Option<&'static AtomicU64>> = OnceLock::new();
    let shared = SHARED.get_or_init(|| unsafe {
        let name = w!("Local\\lazydog-input");
        let memory = CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, 8, name).ok()?;
        MapViewOfFile(memory, FILE_MAP_ALL_ACCESS, 0, 0, 8).Value.cast::<AtomicU64>().as_ref()
    });
    shared.unwrap_or(&ALONE)
}

/// The moment of the user's last real key press or mouse move, in system ticks.
fn last_input() -> u32 {
    let (newest, own) = (newest_input(), own_input().load(Ordering::Relaxed));
    if newest == (own >> 32) as u32 { own as u32 } else { newest }
}

fn ticks_since(tick: u32) -> u32 {
    unsafe { GetTickCount() }.wrapping_sub(tick)
}

/// Looks whether the user holds a key or a button of the mouse down, and returns the moment they
/// were last seen to, in system ticks. `Focus` looks all the time.
pub fn last_press() -> u32 {
    static PRESSED: AtomicU32 = AtomicU32::new(0);
    let is_down = |mut keys: std::ops::RangeInclusive<i32>| keys.any(|k| unsafe { GetAsyncKeyState(k) } < 0);
    // The buttons of the mouse come first. Windows repeats a key that is held, but not a stuck one.
    if is_down(1..=6) || ticks_since(last_input()) < 1000 && is_down(8..=254) {
        PRESSED.store(unsafe { GetTickCount() }, Ordering::Relaxed);
    }
    PRESSED.load(Ordering::Relaxed)
}

fn newest_input() -> u32 {
    let mut last = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        let _ = GetLastInputInfo(&mut last);
    }
    last.dwTime
}

pub fn foreground() -> Option<HWND> {
    let hwnd = unsafe { GetForegroundWindow() };
    (!hwnd.is_invalid()).then_some(hwnd)
}

/// Whether a window is this one, or a menu, list or dialog of it.
pub fn belongs_to(other: HWND, hwnd: HWND) -> bool {
    unsafe { GetAncestor(other, GA_ROOTOWNER) == hwnd }
}

/// Puts the window the user was in back in front, after Firefox came forward on its own.
pub fn give_back(to: Option<HWND>) {
    let Some(hwnd) = to.filter(|h| is_open(*h) && foreground() != Some(*h)) else { return };
    // Windows lets only the program that gave the last input change the front. A move of the
    // mouse by nothing counts, and changes nothing.
    let nothing = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: MOUSEEVENTF_MOVE, ..Default::default() } },
    };
    let _alone = Lock::take("front", Duration::from_millis(200));
    for _ in 0..3 {
        let before = last_input();
        unsafe {
            SendInput(&[nothing], std::mem::size_of::<INPUT>() as i32);
            let _ = SetForegroundWindow(hwnd);
        }
        own_input().store((newest_input() as u64) << 32 | before as u64, Ordering::Relaxed);
        if foreground() == Some(hwnd) {
            break;
        }
    }
}

/// Lets the button of a window in the taskbar flash, until the user comes or it is stopped.
pub fn call_to(hwnd: HWND) {
    flash(hwnd, FLASHW_TRAY | FLASHW_TIMERNOFG, 0);
}

/// Lets it flash a few times and stay lit. Windows then shows it on the user's desktop too.
pub fn light_up(hwnd: HWND) {
    flash(hwnd, FLASHW_TRAY, 4);
}

/// Stops the button of a window in the taskbar from asking for attention, as Windows also makes it
/// do when a program wants the front and does not get it.
pub fn stop_flashing(hwnd: HWND) {
    flash(hwnd, FLASHW_STOP, 0);
}

fn flash(hwnd: HWND, how: FLASHWINFO_FLAGS, times: u32) {
    let size = std::mem::size_of::<FLASHWINFO>() as u32;
    let _ = unsafe { FlashWindowEx(&FLASHWINFO { cbSize: size, hwnd, dwFlags: how, uCount: times, dwTimeout: 0 }) };
}

/// Firefox handles the input of all its windows on one thread, with one key state and one
/// pressed mouse button. A turn keeps the input of agents that work at the same time from
/// mixing, also between servers.
pub struct Turn {
    behind: Option<Behind>,
    _lock: Lock,
}

/// Keeps a window behind the one the user is in, when both are of the same Firefox. Firefox
/// brings a window that it clicks in to the front, but not a disabled one, which still takes
/// posted input. For a new address, a new tab or a pop-up it asks for the front all the same: then
/// the user's window gets it back at once.
pub struct Behind {
    hwnd: HWND,
    end: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Behind {
    pub fn keep(hwnd: HWND) -> Option<Behind> {
        let front = users_window_beside(hwnd)?;
        // The window of another agent has a guard of its own.
        let users = agent_in(front).is_none().then_some(front.0 as isize);
        if !unsafe { IsWindowEnabled(hwnd) }.as_bool() {
            return None;
        }
        let _ = unsafe { EnableWindow(hwnd, false) };
        let (end, ended) = channel::<()>();
        let kept = hwnd.0 as isize;
        let pid = pid_of(hwnd);
        let old: Vec<isize> = top_level().into_iter().filter(|h| pid_of(*h) == pid).map(|h| h.0 as isize).collect();
        let is_new = move |h: HWND| !old.contains(&(h.0 as isize)) && pid_of(h) == pid && class_of(h) == BROWSER_WINDOW;
        let thread = std::thread::spawn(move || {
            let mut pressed: Option<Instant> = None;
            while ended.recv_timeout(Duration::from_millis(1)) == Err(RecvTimeoutError::Timeout) {
                // The user may pick this window themselves, with the taskbar or Alt+Tab, or open
                // one of their own, with the mouse or Ctrl+N.
                if [VK_LBUTTON, VK_MBUTTON, VK_MENU, VK_LWIN, VK_CONTROL].iter().any(|k| unsafe { GetAsyncKeyState(k.0 as i32) } < 0) {
                    pressed = Some(Instant::now());
                }
                let by_user = pressed.is_some_and(|t| t.elapsed() < Duration::from_millis(500));
                if !by_user && foreground().is_some_and(|h| h.0 as isize == kept || is_new(h)) {
                    give_back(users.map(|u| HWND(u as *mut _)));
                }
            }
        });
        Some(Behind { hwnd, end: Some(end), thread: Some(thread) })
    }

    /// Lets the buttons and questions of Firefox itself work, which take nothing in a disabled
    /// window. The user's window still gets the front back.
    pub fn enable(&self) {
        let _ = unsafe { EnableWindow(self.hwnd, true) };
    }
}

impl Drop for Behind {
    fn drop(&mut self) {
        self.end.take();
        let _ = self.thread.take().map(JoinHandle::join);
        let _ = unsafe { EnableWindow(self.hwnd, true) };
    }
}

/// A lock between threads and between servers, held until dropped. The thread that has it may
/// take it several times over.
struct Lock(HANDLE);

impl Lock {
    fn take(name: &str, patience: Duration) -> Option<Lock> {
        let name = wide(&format!("Local\\lazydog-{name}"));
        let mutex = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }.ok()?;
        if matches!(unsafe { WaitForSingleObject(mutex, patience.as_millis() as u32) }, WAIT_OBJECT_0 | WAIT_ABANDONED) {
            return Some(Lock(mutex));
        }
        drop(Handle(mutex));
        None
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

impl Turn {
    /// Only one agent has the turn.
    pub fn take(hwnd: HWND) -> Result<Turn> {
        let lock = Lock::take(&format!("turn-{}", pid_of(hwnd)), Duration::from_secs(15));
        let lock = lock.ok_or("another agent has kept Firefox busy for too long: try again")?;
        Ok(Turn { behind: None, _lock: lock })
    }

    /// Makes the window whole again before the turn ends.
    pub fn enable(&mut self) {
        self.behind = None;
    }
}

/// The focus inside Firefox. All windows of one Firefox share it, and keys go to the window
/// that has it, whichever window they are sent to. Firefox passes it on when it is told that a
/// window became active: that changes nothing outside Firefox. When the user is in another
/// window of the same Firefox, it goes back there as soon as they press anything, and soon after
/// each step when they moved the mouse or typed a moment ago.
pub struct Focus {
    lent: Arc<Lent>,
}

#[derive(Default)]
struct Lent {
    /// The window that has the focus for Claude, or 0.
    to: AtomicIsize,
    /// Since when, in system ticks.
    since: AtomicU32,
}

impl Focus {
    pub fn new() -> Focus {
        let lent = Arc::new(Lent::default());
        let watched = Arc::downgrade(&lent);
        std::thread::spawn(move || {
            let mut before = (last_input(), last_press());
            while let Some(lent) = watched.upgrade() {
                let now = (last_input(), last_press());
                let is_out = lent.to.load(Ordering::Relaxed) != 0;
                // Until a page has handled a click it needs the focus, for full screen say.
                let has_had_it = ticks_since(lent.since.load(Ordering::Relaxed)) > 300;
                let will_type_on = ticks_since(now.1) < 10_000;
                if is_out && (now.1 != before.1 || has_had_it && (now.0 != before.0 || will_type_on)) {
                    give_focus_back(&lent.to);
                }
                before = now;
                drop(lent);
                std::thread::sleep(Duration::from_millis(if is_out { 8 } else { 40 }));
            }
        });
        Focus { lent }
    }

    /// Takes the turn and gives a window the focus. The user may be typing in this Firefox: a
    /// pause in that comes first.
    pub fn take(&self, hwnd: HWND) -> Result<Turn> {
        let mut turn = Turn::take(hwnd)?;
        if is_used(hwnd) {
            self.give_back(); // or what they type while this waits lands in Claude's page
            wait_for_pause(hwnd);
        }
        turn.behind = Behind::keep(hwnd);
        self.lent.since.store(unsafe { GetTickCount() }, Ordering::Relaxed);
        self.lent.to.store(hwnd.0 as isize, Ordering::Relaxed);
        activate(hwnd)?;
        Ok(turn)
    }

    pub fn give_back(&self) {
        give_focus_back(&self.lent.to);
    }

    /// Whether the window has the focus for Claude.
    pub fn is_with(&self, hwnd: HWND) -> bool {
        self.lent.to.load(Ordering::Relaxed) == hwnd.0 as isize
    }
}

fn give_focus_back(lent: &AtomicIsize) {
    let hwnd = HWND(lent.load(Ordering::Relaxed) as *mut _);
    if hwnd.is_invalid() {
        return;
    }
    let Ok(_turn) = Turn::take(hwnd) else { return };
    lent.store(0, Ordering::Relaxed);
    if let Some(users) = users_window_beside(hwnd) {
        let _ = activate(users);
    }
}

/// The window that the user is in, when it is another one of the same Firefox.
pub fn users_window_beside(hwnd: HWND) -> Option<HWND> {
    foreground().filter(|f| *f != hwnd && shares_firefox(*f, hwnd))
}

/// Whether a window is kept behind the user's, see `Behind`.
pub fn is_behind(hwnd: HWND) -> bool {
    !unsafe { IsWindowEnabled(hwnd) }.as_bool()
}

fn activate(hwnd: HWND) -> Result<()> {
    // The upper half says the window is minimized. Windows then leaves its own focus alone.
    post(hwnd, WM_ACTIVATE, 1 << 16 | WA_ACTIVE as usize, 0)?;
    post(hwnd, WM_SETFOCUS, 0, 0)
}

fn shares_firefox(front: HWND, hwnd: HWND) -> bool {
    pid_of(front) == pid_of(hwnd) && class_of(front) == BROWSER_WINDOW
}

/// Whether the user types or clicks in a window of this Firefox, or has only just stopped. Moves of
/// the mouse do not count.
fn is_used(hwnd: HWND) -> bool {
    foreground().is_some_and(|f| shares_firefox(f, hwnd)) && ticks_since(last_press()) < 500
}

/// Waits while the user does so. Other agents wait up to 15 seconds for the turn.
fn wait_for_pause(hwnd: HWND) {
    let start = Instant::now();
    while is_used(hwnd) && start.elapsed() < Duration::from_secs(12) {
        std::thread::sleep(Duration::from_millis(15));
    }
}

// ---------------------------------------------------------------- mouse

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    /// Down, up, double click, and the flag that says it is held.
    fn messages(self) -> (u32, u32, u32, usize) {
        match self {
            Button::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, 0x01),
            Button::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, WM_RBUTTONDBLCLK, 0x02),
            Button::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MBUTTONDBLCLK, 0x10),
        }
    }

    /// Windows keeps the buttons among the keys.
    fn key(self) -> VIRTUAL_KEY {
        match self {
            Button::Left => VK_LBUTTON,
            Button::Right => VK_RBUTTON,
            Button::Middle => VK_MBUTTON,
        }
    }
}

/// Hands one input message to Firefox and waits until Firefox has dealt with it. Every piece
/// of input goes this way, so that clicks and keys are handled in the order they were given.
fn post(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> Result<()> {
    let sent = unsafe { SendMessageTimeoutW(hwnd, msg, WPARAM(wparam), LPARAM(lparam), SMTO_ABORTIFHUNG, 4000, None) };
    if sent.0 != 0 {
        return Ok(());
    }
    Err(match unsafe { GetLastError() } {
        ERROR_ACCESS_DENIED => "Firefox refused the input: it runs as administrator and this program does not".into(),
        ERROR_TIMEOUT => "Firefox is busy and did not take the input: wait, then see".into(),
        _ if !is_open(hwnd) => "the window was closed".into(),
        _ => "Firefox did not take the input: wait, then see".into(),
    })
}

pub fn pack(x: i32, y: i32) -> isize {
    (((y as u32 & 0xffff) << 16) | (x as u32 & 0xffff)) as i32 as isize
}

fn in_window(hwnd: HWND, x: i32, y: i32) -> isize {
    let mut p = POINT { x, y };
    unsafe {
        let _ = ScreenToClient(hwnd, &mut p);
    }
    pack(p.x, p.y)
}

pub fn cursor() -> (i32, i32) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    (p.x, p.y)
}

/// Whether the real mouse is over this window right now.
pub fn has_cursor(hwnd: HWND) -> bool {
    unsafe { GetAncestor(under_cursor(), GA_ROOT) == hwnd }
}

/// Whether the real mouse is over another window of the same Firefox.
pub fn cursor_beside(hwnd: HWND) -> bool {
    pid_of(under_cursor()) == pid_of(hwnd) && !has_cursor(hwnd)
}

fn under_cursor() -> HWND {
    let (x, y) = cursor();
    window_at(x, y)
}

fn window_at(x: i32, y: i32) -> HWND {
    unsafe { WindowFromPoint(POINT { x, y }) }
}

/// Whether a point of the screen shows a window, or something that belongs to it.
pub fn lies_at(hwnd: HWND, x: i32, y: i32) -> bool {
    belongs_to(window_at(x, y), hwnd)
}

/// The window that has captured the mouse for a thread.
pub fn capture_of(thread: u32) -> Option<HWND> {
    let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
    (!info.hwndCapture.is_invalid()).then_some(info.hwndCapture)
}

pub fn thread_of(hwnd: HWND) -> u32 {
    unsafe { GetWindowThreadProcessId(hwnd, None) }
}

/// Goes with a mouse message when no button is held. Firefox ends its capture of the mouse on a
/// message without any button, and then asks Windows to watch for the mouse leaving. It reads
/// the buttons that pages see from the key state, so they do not see this one.
const QUIET: usize = 0x02;

/// Makes hovers in a window last. When a pointer enters, Firefox asks Windows to tell it when
/// the mouse leaves, and Windows tells it at once if the real mouse is elsewhere. Firefox does
/// not ask about a pointer that enters with a button held. So this one presses the middle button
/// on Firefox's `bar`, enters, and releases it beside the window: that does nothing. A press
/// beside the window works too, but takes the focus from the page.
pub fn enter(hwnd: HWND, x: i32, y: i32, bar: Option<(i32, i32)>) {
    let r = window_rect(hwnd);
    let beside = (r.left - 40, r.top + 10);
    let from = bar.unwrap_or(beside);
    let _ = press(hwnd, from.0, from.1, Button::Middle);
    let _ = move_to(hwnd, x, y, Some(Button::Middle));
    let _ = post(hwnd, Button::Middle.messages().1, QUIET, in_window(hwnd, beside.0, beside.1));
    free_mouse(hwnd, x, y);
}

/// Takes Claude's pointer out of a window, which then follows the real mouse as before.
pub fn leave(hwnd: HWND) {
    const WM_MOUSELEAVE: u32 = 0x02A3;
    let _ = post(hwnd, WM_MOUSEMOVE, 0, in_window(hwnd, window_rect(hwnd).left + 1, window_rect(hwnd).bottom - 1));
    let _ = post(hwnd, WM_MOUSELEAVE, 0, 0);
}

/// All coordinates are screen pixels.
pub fn move_to(hwnd: HWND, x: i32, y: i32, held: Option<Button>) -> Result<()> {
    post(hwnd, WM_MOUSEMOVE, held.map_or(QUIET, |b| b.messages().3), in_window(hwnd, x, y))
}

pub fn press(hwnd: HWND, x: i32, y: i32, button: Button) -> Result<()> {
    let (down, _, _, held) = button.messages();
    post(hwnd, down, held, in_window(hwnd, x, y))
}

pub fn release(hwnd: HWND, x: i32, y: i32, button: Button) -> Result<()> {
    let done = post(hwnd, button.messages().1, QUIET, in_window(hwnd, x, y));
    free_mouse(hwnd, x, y);
    done
}

/// Ends the capture of the mouse that Firefox keeps after a quiet release. Claude's pointer
/// stays at the point.
fn free_mouse(hwnd: HWND, x: i32, y: i32) {
    // Windows answers this by sending the real mouse to whatever is under it. If that is the
    // window itself, the capture can stay until the user moves the mouse. If it is another
    // window of this Firefox, that one gets the pointer: this takes it back.
    if !has_cursor(hwnd) {
        let _ = joined(hwnd, |_| unsafe { ReleaseCapture() });
        if cursor_beside(hwnd) {
            drained(hwnd);
            let _ = move_to(hwnd, x, y, None);
        }
    }
}

/// How far the pointer steps aside before a click. Firefox takes a press at the place of the last
/// one, in whichever window that was, for a double click, unless the pointer was away in between.
fn aside() -> i32 {
    unsafe { GetSystemMetrics(SM_CXDOUBLECLK) }.max(4)
}

/// Clicks a point. `mods` are keys that are down meanwhile, like Ctrl to pick one more choice.
pub fn click(hwnd: HWND, x: i32, y: i32, button: Button, count: u32, mods: &[(VIRTUAL_KEY, VIRTUAL_KEY)]) -> Result<()> {
    let (down, _, double, held) = button.messages();
    let pressed_keys = [mods, &[(button.key(), button.key())]].concat();
    with_keys(hwnd, mods, |before| {
        for at in [x - aside(), x] {
            move_to(hwnd, at, y, None)?;
        }
        std::thread::sleep(Duration::from_millis(3)); // for a real mouse move that lies waiting
        for i in 0..count.clamp(1, 3) {
            hold(before, &pressed_keys);
            let pressed = post(hwnd, if i == 1 { double } else { down }, held, in_window(hwnd, x, y));
            hold(before, mods);
            // Firefox may get the real mouse here, and take it for a drag that selects text. It
            // handles a move that is not waited for in one go with the release.
            let _ = unsafe { SendNotifyMessageW(hwnd, WM_MOUSEMOVE, WPARAM(QUIET), LPARAM(in_window(hwnd, x, y))) };
            pressed.and(release(hwnd, x, y, button))?;
        }
        Ok(())
    })
}

/// Clicks something that shows only while the pointer hovers. As long as a button is pressed,
/// Windows can send Firefox the real mouse as well, which would close it. Firefox takes messages
/// that lie waiting in one go, with nothing in between.
pub fn click_hovered(hwnd: HWND, x: i32, y: i32, button: Button) -> Result<()> {
    let (down, up, _, held) = button.messages();
    let (beside, at) = (in_window(hwnd, x - aside(), y), in_window(hwnd, x, y));
    with_keys(hwnd, &[], |_| {
        for (msg, wparam, at) in [(WM_MOUSEMOVE, QUIET, beside), (WM_MOUSEMOVE, QUIET, at), (down, held, at)] {
            let _ = unsafe { SendNotifyMessageW(hwnd, msg, WPARAM(wparam), LPARAM(at)) };
        }
        let released = post(hwnd, up, QUIET, at);
        free_mouse(hwnd, x, y);
        released
    })
}

/// Drags from one point to another. `sees` gets every point of the way. For elements that can
/// be dragged and dropped, Firefox starts a drag loop: from then on that is steered. Everything
/// else, like a slider, follows the pointer.
pub fn drag(hwnd: HWND, from: (i32, i32), to: (i32, i32), mut sees: impl FnMut(i32, i32)) -> Result<()> {
    let thread = thread_of(hwnd);
    let far = ((to.0 - from.0) as f32).hypot((to.1 - from.1) as f32);
    let steps = (far / 28.0).clamp(12.0, 30.0) as i32;
    // A few small moves first: they are what makes Firefox start a drag.
    let along = |part: f32| (from.0 + ((to.0 - from.0) as f32 * part) as i32, from.1 + ((to.1 - from.1) as f32 * part) as i32);
    let nudge = |i: i32| along((i * 4) as f32 / far.max(16.0));
    let point = |i: i32| along(i as f32 / steps as f32);
    // Firefox answers no message from the moment its loop starts, so these are queued.
    let mut go = |(x, y): (i32, i32)| {
        let done = match drag::loop_of(thread) {
            Some(window) => drag::steer(window, (x, y)),
            None => queue(hwnd, WM_MOUSEMOVE, Button::Left.messages().3, in_window(hwnd, x, y)),
        };
        sees(x, y);
        std::thread::sleep(drag::BEAT);
        done
    };
    let _shield = Shield::against_mouse(hwnd, Some(to));
    let _lift = uncover(hwnd, to.0, to.1);
    move_to(hwnd, from.0, from.1, None)?;
    // The page hears a moment later that its window has the focus. Drawing boards end a line then.
    std::thread::sleep(Duration::from_millis(80));
    with_keys(hwnd, &[(VK_LBUTTON, VK_LBUTTON)], |before| {
        press(hwnd, from.0, from.1, Button::Left)?;
        std::thread::sleep(Duration::from_millis(30));
        let _ = unsafe { EnableWindow(hwnd, true) }; // or nothing can be dropped on it
        let nudged = (1..=4).map(nudge).try_for_each(&mut go);
        // When Firefox is busy, the loop starts late: it must not miss the way to the target.
        (0..50).find(|_| drag::loop_of(thread).is_some() || answers(hwnd, 20));
        let moved = nudged.and_then(|_| (1..=steps).map(point).try_for_each(&mut go));
        // Another window may have opened over the target meanwhile.
        let _lift = uncover(hwnd, to.0, to.1);
        let moved = moved.and_then(|_| std::iter::repeat_n(to, 6).try_for_each(&mut go));
        hold(before, &[]);
        if drag::loop_of(thread).is_some() {
            drag::drop_at(thread, to);
            return moved;
        }
        moved.and(release(hwnd, to.0, to.1, Button::Left))
    })
}

/// Turns the wheel; positive notches scroll down or right.
pub fn wheel(hwnd: HWND, x: i32, y: i32, notches: i32, sideways: bool) -> Result<()> {
    let (msg, step) = if sideways { (WM_MOUSEHWHEEL, 120) } else { (WM_MOUSEWHEEL, -120) };
    for _ in 0..notches.abs().min(100) {
        let delta = (step * notches.signum()) as i16 as u16 as usize;
        // Firefox scrolls only for wheel messages that come through its queue.
        queue(hwnd, msg, delta << 16, pack(x, y))?;
    }
    drained(hwnd);
    Ok(())
}

/// Keeps a point of a window free of whatever covered it, until dropped.
pub struct Lift {
    raised: Option<HWND>,
    aside: Vec<HWND>,
    _order: Option<Lock>,
}

/// A turn of the wheel and a drop go to whatever window lies at the point. When that is another
/// one, this lifts the window above it, without giving it the focus. Needs the turn, or another
/// agent lifts its own window in between.
pub fn uncover(hwnd: HWND, x: i32, y: i32) -> Lift {
    let mut lift = Lift { raised: None, aside: Vec::new(), _order: keep_order() };
    // Under the badge of another agent may lie the window of that agent.
    for _ in 0..6 {
        let at = window_at(x, y);
        if at.is_invalid() || belongs_to(at, hwnd) {
            break;
        }
        if pid_of(at) == std::process::id() {
            // A badge always lies above its window. Points pass through it while it is disabled.
            let _ = unsafe { EnableWindow(at, false) };
            lift.aside.push(at);
        } else {
            lift.raised = lift.raised.or((!is_on_top(hwnd)).then_some(hwnd));
            place(hwnd, None, Some(HWND_TOPMOST));
            std::thread::sleep(Duration::from_millis(60));
        }
    }
    lift
}

/// A small see-through window under the real mouse, until dropped. It has a thread of its own:
/// the one that drags shares its mouse with Firefox.
pub struct Shield {
    end: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Shield {
    /// How far it extends from the mouse to each side.
    const REACH: i32 = 24;

    /// Whenever a window opens or moves, Windows sends the place of the resting real mouse to
    /// what lies under it. That would end a hover, or pull a drag there, when it is a window of
    /// this Firefox. A drop needs its point free. During a hover, a mouse that the user moves
    /// gets through.
    pub fn against_mouse(hwnd: HWND, drop: Option<(i32, i32)>) -> Shield {
        let (firefox, hwnd) = (pid_of(hwnd), hwnd.0 as isize);
        let ((end, ended), (tell, told)) = (channel::<()>(), channel());
        let thread = std::thread::spawn(move || {
            let style = WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
            let made = unsafe { CreateWindowExW(style, w!("Button"), PCWSTR::null(), WS_POPUP, 0, 0, 0, 0, None, None, None, None) };
            let Ok(window) = made else { return };
            // The least that still takes the mouse.
            let _ = unsafe { SetLayeredWindowAttributes(window, COLORREF(0), 1, LWA_ALPHA) };
            let (mut at, mut moved) = (cursor(), None::<Instant>);
            // Returns whether the shield got the mouse meanwhile.
            let work = || {
                let (mut msg, mut got) = (MSG::default(), false);
                while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                    got |= msg.message == WM_MOUSEMOVE;
                    unsafe { DispatchMessageW(&msg) };
                }
                got
            };
            // The window that had the mouse hears a moment later that it left, and Firefox then
            // ends the hover in all its windows. So that comes first.
            if drop.is_none() && Self::follow(window, firefox, at, false) {
                let start = Instant::now();
                while !work() && start.elapsed() < Duration::from_millis(60) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                drained(HWND(hwnd as *mut _));
            }
            loop {
                if std::mem::replace(&mut at, cursor()) != at {
                    moved = Some(Instant::now());
                }
                let in_the_way = match drop {
                    Some(to) => (to.0 - at.0).abs() <= Self::REACH && (to.1 - at.1).abs() <= Self::REACH,
                    None => moved.is_some_and(|t| t.elapsed() < Duration::from_millis(400)),
                };
                Self::follow(window, firefox, at, in_the_way);
                let _ = tell.send(());
                if ended.recv_timeout(Duration::from_millis(3)) != Err(RecvTimeoutError::Timeout) {
                    break;
                }
                work();
            }
            let _ = unsafe { DestroyWindow(window) };
        });
        let _ = told.recv();
        Shield { end: Some(end), thread: Some(thread) }
    }

    /// Puts the shield under the real mouse when that is over this Firefox. Returns whether it did.
    fn follow(shield: HWND, firefox: u32, (x, y): (i32, i32), in_the_way: bool) -> bool {
        let (r, reach, under) = (window_rect(shield), Self::REACH, under_cursor());
        let central = (r.left + reach - x).abs() < reach / 2 && (r.top + reach - y).abs() < reach / 2;
        unsafe {
            if in_the_way {
                let _ = ShowWindow(shield, SW_HIDE);
            } else if pid_of(under) == firefox || under == shield && !central {
                let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
                return SetWindowPos(shield, Some(HWND_TOPMOST), x - reach, y - reach, 2 * reach, 2 * reach, flags).is_ok();
            }
        }
        false
    }
}

impl Drop for Shield {
    fn drop(&mut self) {
        self.end.take();
        let _ = self.thread.take().map(JoinHandle::join);
    }
}

impl Drop for Lift {
    fn drop(&mut self) {
        if let Some(hwnd) = self.raised {
            place(hwnd, None, Some(HWND_NOTOPMOST));
        }
        for badge in &self.aside {
            let _ = unsafe { EnableWindow(*badge, true) };
        }
    }
}

// ---------------------------------------------------------------- keyboard

const MODIFIERS: &[(&str, VIRTUAL_KEY, VIRTUAL_KEY)] = &[
    ("ctrl", VK_CONTROL, VK_LCONTROL),
    ("control", VK_CONTROL, VK_LCONTROL),
    ("shift", VK_SHIFT, VK_LSHIFT),
    ("alt", VK_MENU, VK_LMENU),
];

fn named_key(name: &str) -> Option<VIRTUAL_KEY> {
    Some(match name {
        "enter" | "return" => VK_RETURN,
        "tab" => VK_TAB,
        "esc" | "escape" => VK_ESCAPE,
        "space" => VK_SPACE,
        "backspace" | "back" => VK_BACK,
        "delete" | "del" => VK_DELETE,
        "insert" => VK_INSERT,
        "up" | "arrowup" => VK_UP,
        "down" | "arrowdown" => VK_DOWN,
        "left" | "arrowleft" => VK_LEFT,
        "right" | "arrowright" => VK_RIGHT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" => VK_PRIOR,
        "pagedown" => VK_NEXT,
        _ => {
            if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<u16>().ok()) {
                return (1..=12).contains(&n).then(|| VIRTUAL_KEY(VK_F1.0 + n - 1));
            }
            return None;
        }
    })
}

#[derive(Debug, PartialEq)]
pub struct Chord {
    pub key: VIRTUAL_KEY,
    /// Each modifier under its general and its left-hand code.
    pub mods: Vec<(VIRTUAL_KEY, VIRTUAL_KEY)>,
    /// The character the key types, when it types one.
    pub types: Option<char>,
}

impl Chord {
    pub fn of(key: VIRTUAL_KEY) -> Chord {
        Chord { key, mods: Vec::new(), types: None }
    }

    /// `Enter`, `Ctrl+A`, `Shift+Tab`, also `{Ctrl}a` and `{Esc}`.
    pub fn parse(text: &str) -> Result<Chord> {
        let named = text.strip_suffix('+').map(|before| format!("{before}+Plus"));
        let spaced = named.as_deref().unwrap_or(text).replace(['{', '}'], "+");
        let mut parts: Vec<&str> = spaced.split('+').map(str::trim).filter(|p| !p.is_empty()).collect();
        let last = match parts.pop().ok_or_else(|| format!("no key in {text:?}"))? {
            sign if sign.eq_ignore_ascii_case("plus") => "+",
            sign if sign.eq_ignore_ascii_case("minus") => "-",
            other => other,
        };
        let mut mods = Vec::new();
        for part in &parts {
            let part = part.to_lowercase();
            let m = MODIFIERS.iter().find(|m| m.0 == part).ok_or_else(|| format!("unknown modifier {part:?} in {text:?}"))?;
            mods.push((m.1, m.2));
        }
        let shift = (VK_SHIFT, VK_LSHIFT);
        let plain = mods.iter().all(|m| *m == shift);
        let mut chars = last.chars();
        let (key, types) = match (named_key(&last.to_lowercase()), chars.next(), chars.next()) {
            (Some(k), ..) => (k, (k == VK_SPACE && plain).then_some(' ')),
            (None, Some(c), None) => {
                // With Ctrl or Alt it is the key that counts, not the case it was written in.
                let c = if plain { c } else { c.to_lowercase().next().unwrap_or(c) };
                let code = unsafe { VkKeyScanW(c as u16) };
                // Letters and digits have the same key codes on layouts without them.
                let code = if code == -1 && c.is_ascii_alphanumeric() { c.to_ascii_uppercase() as i16 } else { code };
                if code == -1 {
                    return Err(format!("no key types {c:?}: use the type step"));
                }
                if code & 0x100 != 0 && !mods.contains(&shift) {
                    mods.push(shift);
                }
                let typed = if mods.contains(&shift) { c.to_uppercase().next().unwrap_or(c) } else { c };
                (VIRTUAL_KEY((code & 0xff) as u16), plain.then_some(typed))
            }
            _ => return Err(format!("unknown key {last:?}: try Enter, Tab, Escape, Down, PageDown, F5, Ctrl+A")),
        };
        Ok(Chord { key, mods, types })
    }

    fn has(&self, m: VIRTUAL_KEY) -> bool {
        self.mods.iter().any(|x| x.0 == m)
    }

    /// Shortcuts that would close things the user has open.
    pub fn closes_browser(&self) -> bool {
        let q = VIRTUAL_KEY(b'Q' as u16);
        let w = VIRTUAL_KEY(b'W' as u16);
        (self.has(VK_CONTROL) && (self.key == q || self.key == w || self.key == VK_F4)) || (self.has(VK_MENU) && self.key == VK_F4)
    }
}

fn key_param(key: VIRTUAL_KEY, up: bool) -> isize {
    let scan = unsafe { MapVirtualKeyW(key.0 as u32, MAPVK_VK_TO_VSC) } & 0xff;
    let extended = [VK_UP, VK_DOWN, VK_LEFT, VK_RIGHT, VK_HOME, VK_END, VK_PRIOR, VK_NEXT, VK_INSERT, VK_DELETE]
        .contains(&key);
    let mut p = 1 | scan << 16;
    if extended {
        p |= 1 << 24;
    }
    if up {
        p |= 0xC000_0000;
    }
    p as i32 as isize
}

/// Holds keys down in Firefox's own key state while `run` works. Firefox reads modifiers there,
/// so the physical keyboard is not involved. Modifiers the user holds at that moment are lifted
/// the same way, so that Enter stays Enter. `run` gets the state from before, for `hold`.
fn with_keys<T>(hwnd: HWND, held: &[(VIRTUAL_KEY, VIRTUAL_KEY)], run: impl FnOnce(&KeyState) -> Result<T>) -> Result<T> {
    joined(hwnd, |shares| {
        if !shares && !held.is_empty() {
            return Err("could not reach Firefox's keyboard state".into());
        }
        let mut before: KeyState = [0; 256];
        let _ = unsafe { GetKeyboardState(&mut before) };
        hold(&before, held);
        let done = run(&before);
        let _ = unsafe { SetKeyboardState(&before) };
        done
    })
}

/// Which keys and mouse buttons are down, one byte for each.
type KeyState = [u8; 256];

/// Runs `work` while this thread shares the input state of Firefox's thread: which keys are
/// down, and which window has captured the mouse. `work` is told whether that succeeded.
fn joined<T>(hwnd: HWND, work: impl FnOnce(bool) -> T) -> T {
    thread_local!(static JOINED: Cell<bool> = const { Cell::new(false) });
    if JOINED.get() {
        return work(true);
    }
    let (me, them) = (unsafe { GetCurrentThreadId() }, thread_of(hwnd));
    let shares = unsafe { AttachThreadInput(me, them, true) }.as_bool();
    JOINED.set(shares);
    let done = work(shares);
    if JOINED.take() {
        let _ = unsafe { AttachThreadInput(me, them, false) };
    }
    done
}

/// Sets the key state of the joined thread: these keys down, all other modifiers up.
fn hold(from: &KeyState, held: &[(VIRTUAL_KEY, VIRTUAL_KEY)]) {
    let mut state = *from;
    for key in [VK_CONTROL, VK_LCONTROL, VK_RCONTROL, VK_SHIFT, VK_LSHIFT, VK_RSHIFT, VK_MENU, VK_LMENU, VK_RMENU, VK_LWIN, VK_RWIN] {
        state[key.0 as usize] &= 0x7f;
    }
    for (generic, left) in held {
        state[generic.0 as usize] |= 0x80;
        state[left.0 as usize] |= 0x80;
    }
    let _ = unsafe { SetKeyboardState(&state) };
}

/// The messages of one key press. Firefox types nothing for a key alone: a key that types
/// needs its character between down and up, as Windows would add it.
fn strike(hwnd: HWND, chord: &Chord) -> Result<()> {
    let alt = chord.has(VK_MENU) && !chord.has(VK_CONTROL);
    let (down, up) = if alt { (WM_SYSKEYDOWN, WM_SYSKEYUP) } else { (WM_KEYDOWN, WM_KEYUP) };
    let context = if alt { 1 << 29 } else { 0 };
    let key = chord.key.0 as usize;
    post(hwnd, down, key, key_param(chord.key, false) | context)?;
    if let Some(c) = chord.types {
        post(hwnd, WM_CHAR, c as usize, key_param(chord.key, false))?;
    }
    post(hwnd, up, key, key_param(chord.key, true) | context)
}

/// Presses a key, alone or with modifiers.
pub fn send_chord(hwnd: HWND, chord: &Chord) -> Result<()> {
    with_keys(hwnd, &chord.mods, |_| strike(hwnd, chord))
}

/// Types a character beyond the basic plane, such as an emoji, the way Windows does: a press of
/// VK_PACKET for each half. Firefox joins the halves when each one is in its queue by the time it
/// handles the key.
fn strike_halves(hwnd: HWND, c: char) -> Result<()> {
    let up = || queue(hwnd, WM_KEYUP, VK_PACKET.0 as usize, 0xC000_0001_u32 as i32 as isize);
    up()?; // keeps Firefox busy until the rest is queued
    for half in c.encode_utf16(&mut [0; 2]) {
        queue(hwnd, WM_KEYDOWN, VK_PACKET.0 as usize, 1)?;
        queue(hwnd, WM_CHAR, *half as usize, 1)?;
        up()?;
    }
    drained(hwnd);
    Ok(())
}

/// Queues a message without waiting. Only for what Firefox handles from its queue alone.
pub fn queue(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> Result<()> {
    unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(lparam)) }.map_err(|_| "Firefox did not take the input".to_string())
}

/// Gives Firefox the time to work through what was queued, so that later input comes later.
fn drained(hwnd: HWND) {
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(2));
        let _ = post(hwnd, WM_NULL, 0, 0);
    }
}

/// Whether Firefox answers within some milliseconds.
fn answers(hwnd: HWND, within: u32) -> bool {
    unsafe { SendMessageTimeoutW(hwnd, WM_NULL, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, within, None) }.0 != 0
}

/// Waits until Firefox answers at once, several times in a row. It is busy for a while after it
/// opened a window. `meanwhile` runs every few milliseconds.
pub fn calm(hwnd: HWND, meanwhile: impl Fn()) {
    let (start, mut quick) = (Instant::now(), 0);
    while quick < 6 && start.elapsed() < Duration::from_secs(2) {
        quick = if answers(hwnd, 5) { quick + 1 } else { 0 };
        meanwhile();
        std::thread::sleep(Duration::from_millis(8));
    }
}

/// The keys that make a new line in a typed text.
#[derive(Clone, Copy, PartialEq)]
pub enum LineBreak {
    Enter,
    ShiftEnter,
}

/// Text up to this long is typed key by key, for pages that listen to keys. Longer text goes in
/// as characters alone, which is about three times faster.
const KEY_BY_KEY: usize = 400;

/// Types text. A character that a plain key or Shift types on Firefox's keyboard layout comes
/// with that key, any other comes alone. Stops when the user comes to or leaves another window of
/// this Firefox, because the focus goes there with them, or presses something in one. Returns what
/// is still to type.
pub fn type_text(hwnd: HWND, text: &str, line_break: LineBreak) -> Result<&str> {
    let layout = unsafe { GetKeyboardLayout(thread_of(hwnd)) };
    let keys = text.chars().count() <= KEY_BY_KEY;
    let shift = [(VK_SHIFT, VK_LSHIFT)];
    let (front, is_beside, pressed) = (foreground(), users_window_beside(hwnd).is_some(), last_press());
    with_keys(hwnd, &[], |before| {
        let mut shifted = false;
        for (at, c) in text.char_indices() {
            let now = foreground();
            let moved = now != front && [front, now].into_iter().flatten().any(|h| !is_open(h) || shares_firefox(h, hwnd));
            if moved || is_beside && last_press() != pressed {
                return Ok(&text[at..]);
            }
            let code = unsafe { VkKeyScanExW(c as u16, layout) };
            let chord = match c {
                '\n' => Chord::of(VK_RETURN),
                '\t' => Chord::of(VK_TAB),
                '\u{10000}'.. => {
                    strike_halves(hwnd, c)?;
                    continue;
                }
                _ if keys && (0..0x200).contains(&code) => Chord { types: Some(c), ..Chord::of(VIRTUAL_KEY(code as u16 & 0xff)) },
                _ => {
                    post(hwnd, WM_CHAR, c as usize, 1)?;
                    continue;
                }
            };
            let wants_shift = if c == '\n' { line_break == LineBreak::ShiftEnter } else { chord.types.is_some() && code & 0x100 != 0 };
            if wants_shift != shifted {
                shifted = wants_shift;
                hold(before, if shifted { &shift } else { &[] });
            }
            strike(hwnd, &chord)?;
        }
        Ok("")
    })
}

// ---------------------------------------------------------------- dialogs of Windows

/// The dialog of Windows that belongs to a browser window, if one is up: for a file or a colour.
pub fn dialog_of(owner: HWND) -> Option<HWND> {
    top_level().into_iter().find(|&h| unsafe {
        IsWindowVisible(h).as_bool() && class_of(h) == "#32770" && GetWindow(h, GW_OWNER) == Ok(owner)
    })
}

/// Makes a window see-through for the eye and for the mouse, or visible again.
pub fn veil(hwnd: HWND, on: bool) {
    let see_through = (WS_EX_LAYERED | WS_EX_TRANSPARENT).0 as i32;
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE);
        if on {
            SetWindowLongW(hwnd, GWL_EXSTYLE, style | see_through);
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
        } else if style & see_through != 0 {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            SetWindowLongW(hwnd, GWL_EXSTYLE, style & !see_through);
        }
    }
}

/// Shows a window without putting what lies under it to sleep. Firefox stops the pages of windows
/// that are all covered by solid ones, and one that is see-through by the least step is not solid.
pub fn unveil(hwnd: HWND) {
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE) & !WS_EX_TRANSPARENT.0 as i32;
        SetWindowLongW(hwnd, GWL_EXSTYLE, style | WS_EX_LAYERED.0 as i32);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 254, LWA_ALPHA);
    }
}

/// Writes a text into a field of a dialog. Returns whether it stands there now.
fn write(field: HWND, text: &str) -> bool {
    let new = wide(text);
    let mut now = [0u16; 2048];
    let mut length = 0usize;
    unsafe {
        SendMessageTimeoutW(field, WM_SETTEXT, WPARAM(0), LPARAM(new.as_ptr() as isize), SMTO_ABORTIFHUNG, 2000, None);
        SendMessageTimeoutW(field, WM_GETTEXT, WPARAM(now.len()), LPARAM(now.as_mut_ptr() as isize), SMTO_ABORTIFHUNG, 2000, Some(&mut length));
    }
    String::from_utf16_lossy(&now[..length.min(now.len())]) == text
}

/// Fills a dialog and presses its OK or Open button. The dialog shows before it is ready to
/// listen, so that is done again for as long as it stays. `nap` waits for some milliseconds.
fn answer_dialog(dialog: HWND, nap: impl Fn(u64), fill: impl Fn() -> bool) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(8);
    while is_open(dialog) {
        if Instant::now() >= end {
            return Err("the dialog of Windows did not take the answer".into());
        }
        nap(40);
        let Ok(button) = (unsafe { GetDlgItem(Some(dialog), 1) }) else { continue };
        if !fill() {
            continue;
        }
        // As if the button had been clicked: its number, and the button itself.
        let _ = queue(dialog, WM_COMMAND, 1, button.0 as isize);
        for _ in 0..12 {
            nap(20);
            if !is_open(dialog) {
                break;
            }
        }
    }
    Ok(())
}

/// Gives a file dialog its files and closes it.
pub fn answer_file_dialog(dialog: HWND, files: &[String], nap: impl Fn(u64)) -> Result<()> {
    const FILE_NAME: i32 = 0x47C;
    let line = if files.len() == 1 { files[0].clone() } else { files.iter().map(|f| format!("\"{f}\"")).collect::<Vec<_>>().join(" ") };
    answer_dialog(dialog, nap, || {
        // The name goes into the edit box that sits inside two nested combo boxes.
        let field = unsafe { GetDlgItem(Some(dialog), FILE_NAME) }.ok().and_then(|combo| {
            let inner = unsafe { FindWindowExW(Some(combo), None, w!("ComboBox"), PCWSTR::null()) }.ok()?;
            unsafe { FindWindowExW(Some(inner), None, w!("Edit"), PCWSTR::null()) }.ok()
        });
        field.is_some_and(|f| write(f, &line))
    })
}

/// Gives a colour dialog its colour, as red, green and blue, and closes it.
pub fn answer_colour_dialog(dialog: HWND, colour: [u8; 3], nap: impl Fn(u64)) -> Result<()> {
    const RED: i32 = 706; // green and blue follow
    answer_dialog(dialog, nap, || {
        let field = |i: i32| unsafe { GetDlgItem(Some(dialog), RED + i) }.ok();
        (0..3).all(|i| field(i).is_some_and(|f| write(f, &colour[i as usize].to_string())))
    })
}

pub fn dismiss(dialog: HWND) {
    let _ = queue(dialog, WM_COMMAND, 2, 0);
}

// ---------------------------------------------------------------- pictures

pub struct Picture {
    pub width: usize,
    pub height: usize,
    /// Blue, green, red, unused.
    pub bgrx: Vec<u8>,
}

impl Picture {
    pub fn crop(&self, x: i32, y: i32, w: i32, h: i32) -> Picture {
        let x0 = x.clamp(0, self.width as i32) as usize;
        let y0 = y.clamp(0, self.height as i32) as usize;
        let x1 = (x + w).clamp(x0 as i32, self.width as i32) as usize;
        let y1 = (y + h).clamp(y0 as i32, self.height as i32) as usize;
        let mut out = Vec::with_capacity((x1 - x0) * (y1 - y0) * 4);
        for row in y0..y1 {
            out.extend_from_slice(&self.bgrx[(row * self.width + x0) * 4..(row * self.width + x1) * 4]);
        }
        Picture { width: x1 - x0, height: y1 - y0, bgrx: out }
    }

    /// Averages pixels down so the longest side fits. Returns the factor used, 1.0 or less.
    pub fn fit(self, longest: usize) -> (Picture, f32) {
        let side = self.width.max(self.height);
        if side <= longest {
            return (self, 1.0);
        }
        let k = longest as f32 / side as f32;
        let (w, h) = (((self.width as f32 * k) as usize).max(1), ((self.height as f32 * k) as usize).max(1));
        let mut out = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            let (y0, y1) = (y * self.height / h, ((y + 1) * self.height).div_ceil(h).min(self.height));
            for x in 0..w {
                let (x0, x1) = (x * self.width / w, ((x + 1) * self.width).div_ceil(w).min(self.width));
                let mut sum = [0u32; 3];
                for sy in y0..y1 {
                    for sx in x0..x1 {
                        let i = (sy * self.width + sx) * 4;
                        for (total, value) in sum.iter_mut().zip(&self.bgrx[i..i + 3]) {
                            *total += *value as u32;
                        }
                    }
                }
                let n = ((y1 - y0) * (x1 - x0)).max(1) as u32;
                out.extend([(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8, 255]);
            }
        }
        (Picture { width: w, height: h, bgrx: out }, k)
    }

    /// Lets `work` draw on the picture.
    pub fn draw(&mut self, work: impl FnOnce(&mut tiny_skia::Pixmap)) {
        let Some(mut canvas) = tiny_skia::Pixmap::new(self.width as u32, self.height as u32) else { return };
        for (to, from) in canvas.data_mut().chunks_exact_mut(4).zip(self.bgrx.chunks_exact(4)) {
            to.copy_from_slice(&[from[2], from[1], from[0], 255]);
        }
        work(&mut canvas);
        for (to, from) in self.bgrx.chunks_exact_mut(4).zip(canvas.data().chunks_exact(4)) {
            to.copy_from_slice(&[from[2], from[1], from[0], 255]);
        }
    }

    pub fn jpeg(&self, quality: u8) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut out, quality);
        encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::F_1_1); // keeps small text sharp
        encoder
            .encode(&self.bgrx, self.width as u16, self.height as u16, jpeg_encoder::ColorType::Bgra)
            .map_err(|e| e.to_string())?;
        Ok(out)
    }
}

/// The window as Windows last composed it, even when other windows cover it. Its top left
/// corner is that of `GetWindowRect`, returned along with the picture.
pub fn capture(hwnd: HWND) -> Result<(Picture, i32, i32)> {
    unsafe {
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).map_err(|e| e.message())?;
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if w <= 0 || h <= 0 {
            return Err("the window has no size".into());
        }
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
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
        let made = CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0);
        ReleaseDC(None, screen);
        let bitmap = made.map_err(|e| {
            let _ = DeleteDC(dc);
            e.message()
        })?;
        let old = SelectObject(dc, bitmap.into());
        const RENDER_FULL_CONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
        let ok = PrintWindow(hwnd, dc, RENDER_FULL_CONTENT).as_bool();
        let _ = GdiFlush();
        let bgrx = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec();
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        if !ok {
            return Err("Windows could not take the picture".into());
        }
        Ok((Picture { width: w as usize, height: h as usize, bgrx }, r.left, r.top))
    }
}

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// The number of a working agent, counted from 0 over all running servers. It decides the
/// colour of the agent and where its window opens, and is free again when dropped.
pub struct Slot {
    pub number: usize,
    _held: Handle,
}

/// Closes itself. Windows does the same when the process ends, however it ends.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn slot_name(number: usize) -> Vec<u16> {
    wide(&format!("Local\\lazydog-{number}"))
}

impl Slot {
    pub fn claim() -> Slot {
        for number in 0.. {
            let made = unsafe { CreateMutexW(None, false, PCWSTR(slot_name(number).as_ptr())) };
            let taken = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
            let held = Handle(made.unwrap_or_default());
            if !taken {
                // An agent that was cut off may have left its window disabled or see-through.
                for left in windows().iter().filter(|w| agent_in(w.hwnd) == Some(number)) {
                    let _ = unsafe { EnableWindow(left.hwnd, true) };
                    veil(left.hwnd, false);
                    mark(left.hwnd, None);
                }
                return Slot { number, _held: held };
            }
        }
        unreachable!("every number is taken")
    }
}

/// The label that marks a window as one an agent works in.
const MARK: PCWSTR = w!("lazydog");

/// Marks a window as worked in by an agent, or takes the mark away.
pub fn mark(hwnd: HWND, slot: Option<usize>) {
    unsafe {
        let _ = match slot {
            Some(n) => SetPropW(hwnd, MARK, Some(HANDLE((n + 1) as *mut _))),
            None => RemovePropW(hwnd, MARK).map(|_| ()),
        };
    }
}

/// The number of the agent that works in a window. A mark left by one that was cut off does
/// not count.
pub fn agent_in(hwnd: HWND) -> Option<usize> {
    let number = (unsafe { GetPropW(hwnd, MARK) }.0 as usize).checked_sub(1)?;
    let alive = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(slot_name(number).as_ptr())) }.ok()?;
    drop(Handle(alive));
    Some(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_home_survives_its_labels() {
        for (left, top, right, bottom, maximized) in [(15, 7, 1728, 1007, true), (-1900, -40, -20, 900, false), (0, -1080, 1920, -8, true)] {
            let home = Home { normal: RECT { left, top, right, bottom }, maximized };
            assert_eq!(Home::unpack(home.pack()), Some(home));
        }
        assert_eq!(Home::unpack([0, 0]), None);
    }

    #[test]
    fn addresses_cannot_carry_options() {
        assert_eq!(clean_url("example.com").unwrap(), "https://example.com");
        assert_eq!(clean_url("localhost:3000/a").unwrap(), "http://localhost:3000/a");
        assert_eq!(clean_url("https://a.b/x\" -profile \"c").unwrap(), "https://a.b/x%22%20-profile%20%22c");
        for bad in ["javascript:alert(1)", "data:text/html,x", "chrome://browser/", "ftp://x/"] {
            assert!(clean_url(bad).is_err(), "{bad}");
        }
        for no_address in ["", " ", "https://", "two words", "two words.com/a"] {
            assert!(clean_url(no_address).is_err(), "{no_address:?}");
        }
        assert_eq!(clean_url("a.b/two words").unwrap(), "https://a.b/two%20words");
        assert!(clean_url("about:config").is_ok() && clean_url("file:///C:/a b.txt").is_ok());
    }

    #[test]
    fn chords() {
        assert_eq!(Chord::parse("{Esc}").unwrap().key, VK_ESCAPE);
        assert_eq!(Chord::parse("{Ctrl}a").unwrap().key, Chord::parse("ctrl+A").unwrap().key);
        assert_eq!(Chord::parse("ctrl+A").unwrap().types, None);
        assert_eq!(Chord::parse("Ctrl+A").unwrap().mods.len(), 1);
        assert_eq!(Chord::parse("A").unwrap().mods.len(), 1);
        assert_eq!(Chord::parse("a").unwrap().types, Some('a'));
        assert_eq!(Chord::parse("Shift+a").unwrap().types, Some('A'));
        assert_eq!(Chord::parse("Space").unwrap().types, Some(' '));
        assert_eq!(Chord::parse("Enter").unwrap().types, None);
        assert_eq!(Chord::parse("+").unwrap().types, Some('+'));
        assert_eq!(Chord::parse("Ctrl++").unwrap().key, Chord::parse("Ctrl+Plus").unwrap().key);
        assert_eq!(Chord::parse("Ctrl+Minus").unwrap().key, Chord::parse("Ctrl+-").unwrap().key);
        assert!(Chord::parse("Ctrl+W").unwrap().closes_browser());
        assert!(Chord::parse("Ctrl+Shift+Q").unwrap().closes_browser());
        assert!(!Chord::parse("Ctrl+A").unwrap().closes_browser());
        assert!(Chord::parse("Hyper+A").is_err());
        assert!(Chord::parse("").is_err());
    }

    #[test]
    fn fit_keeps_proportions() {
        let p = Picture { width: 400, height: 200, bgrx: vec![200; 400 * 200 * 4] };
        let (p, k) = p.fit(100);
        assert_eq!((p.width, p.height, k), (100, 50, 0.25));
        assert_eq!(p.bgrx[0], 200);
    }
}
