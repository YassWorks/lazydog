//! What the tests need around the server: a Firefox of their own, a client, and a look at the
//! windows on the screen.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use windows::core::{w, BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// A copy of the installed Firefox with a profile of its own, so that no test touches the user's.
/// Stopped and wiped out of the registry when dropped. The copy stays in `target` for next time.
pub struct Lab {
    /// Several can run at the same time, counted from 1.
    number: usize,
    dir: PathBuf,
}

impl Lab {
    pub fn new(number: usize) -> Lab {
        let installed = std::env::var("LAB_FIREFOX").unwrap_or_else(|_| format!("{}\\Mozilla Firefox", std::env::var("ProgramFiles").unwrap()));
        // Compared with the paths that Windows gives, which have no slashes.
        let lab = Lab { number, dir: Path::new(&env!("CARGO_TARGET_TMPDIR").replace('/', "\\")).join(format!("lab-{number}")) };
        lab.stop();
        let version = |dir: &Path| std::fs::read(dir.join("application.ini")).ok();
        if version(&lab.dir.join("firefox")) != version(Path::new(&installed)) {
            println!("copying Firefox from {installed}");
            let _ = std::fs::remove_dir_all(&lab.dir);
            copy(Path::new(&installed), &lab.dir.join("firefox")).expect("Firefox could not be copied: set LAB_FIREFOX to its folder");
        }
        let seen = lab.dir.join("installs-before.txt");
        if !seen.exists() {
            std::fs::write(seen, installs().join("\n")).unwrap();
        }
        let policies = json!({ "policies": { "DisableAppUpdate": true, "DisableTelemetry": true, "DisableDefaultBrowserAgent": true, "DontCheckDefaultBrowser": true, "OverrideFirstRunPage": "", "SkipTermsOfUse": true } });
        std::fs::create_dir_all(lab.dir.join("firefox/distribution")).unwrap();
        std::fs::write(lab.dir.join("firefox/distribution/policies.json"), policies.to_string()).unwrap();
        lab
    }

    /// Starts Firefox with a fresh profile, its window minimized.
    pub fn start(&self, page: &str, maximized: bool) {
        self.stop();
        let profile = self.dir.join("profile");
        let _ = std::fs::remove_dir_all(&profile);
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::create_dir_all(self.dir.join("downloads")).unwrap();
        let mut prefs = vec![
            ("browser.aboutwelcome.enabled", json!(false)),
            ("browser.startup.homepage_override.mstone", json!("ignore")),
            ("browser.startup.page", json!(0)),
            ("browser.sessionstore.resume_from_crash", json!(false)),
            ("toolkit.startup.max_resumed_crashes", json!(-1)),
            ("browser.launcherProcess.enabled", json!(false)),
            ("browser.startup.preXulSkeletonUI", json!(false)),
            ("browser.taskbar.lists.enabled", json!(false)),
            // A new profile asks to be pinned to the taskbar otherwise, and both of these write
            // shortcuts to the Start menu, over those of the installed Firefox.
            ("browser.bypassAutoTriggerActions", json!(true)),
            ("browser.privacySegmentation.createdShortcut", json!(true)),
            ("datareporting.healthreport.uploadEnabled", json!(false)),
            ("browser.download.dir", json!(self.dir.join("downloads"))),
            ("browser.download.folderList", json!(2)),
        ];
        let more: HashMap<String, Value> = std::env::var("LAB_PREFS").map_or(HashMap::new(), |text| serde_json::from_str(&text).expect("LAB_PREFS in JSON"));
        prefs.extend(more.iter().map(|(name, value)| (name.as_str(), value.clone())));
        let lines: String = prefs.iter().map(|(name, value)| format!("user_pref({name:?}, {value});\n")).collect();
        std::fs::write(profile.join("user.js"), lines).unwrap();
        // A part of each window has to show: Firefox opens no page in one that is covered up.
        let (x, y) = (15 + 40 * (self.number - 1), 7 + 25 * (self.number - 1));
        let place = json!({ "screenX": x.to_string(), "screenY": y.to_string(), "width": "1713", "height": "1000", "sizemode": if maximized { "maximized" } else { "normal" } });
        let store = json!({ "chrome://browser/content/browser.xhtml": { "main-window": place } });
        std::fs::write(profile.join("xulstore.json"), store.to_string()).unwrap();

        let exe = self.dir.join("firefox/firefox.exe");
        let mut line: Vec<u16> = format!("\"{}\" -new-instance -profile \"{}\" {page}\0", exe.display(), profile.display()).encode_utf16().collect();
        let start = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESHOWWINDOW,
            wShowWindow: SW_SHOWMINNOACTIVE.0 as u16,
            ..Default::default()
        };
        let mut started = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessW(PCWSTR::null(), Some(PWSTR(line.as_mut_ptr())), None, None, false, PROCESS_CREATION_FLAGS(0), None, PCWSTR::null(), &start, &mut started).expect("Firefox did not start");
            let _ = (CloseHandle(started.hProcess), CloseHandle(started.hThread));
        }
        let shows_page = || {
            let windows = self.windows();
            windows.iter().for_each(Window::lift);
            windows.iter().any(|w| w.title.contains(" — "))
        };
        assert!(until(Duration::from_secs(20), shows_page), "Firefox showed no page: {:?}", self.windows());
        std::thread::sleep(Duration::from_secs(1));
    }

    pub fn stop(&self) {
        let script = format!("Get-Process firefox,crashhelper -EA SilentlyContinue | ? {{ $_.Path -like '{}\\*' }} | Stop-Process -Force", self.dir.display());
        powershell(&script);
        std::thread::sleep(Duration::from_millis(500));
    }

    /// The windows of this Firefox.
    pub fn windows(&self) -> Vec<Window> {
        let own = self.dir.to_string_lossy().to_lowercase();
        Window::all().into_iter().filter(|w| w.program().to_lowercase().starts_with(&own)).collect()
    }

    /// The window that plays the user's.
    pub fn users(&self) -> Window {
        self.windows().into_iter().find(|w| w.agent.is_none()).expect("the user's window")
    }

    pub fn client(&self) -> Client {
        Client::start(&self.dir.to_string_lossy())
    }

    /// Takes out what a Firefox leaves in the registry and in ProgramData for each folder it runs in.
    fn clean(&self) {
        let before = std::fs::read_to_string(self.dir.join("installs-before.txt")).unwrap_or_default();
        let new: Vec<String> = installs().into_iter().filter(|i| !before.lines().any(|b| b == i)).map(|i| format!("'{i}'")).collect();
        let script = include_str!("clean.ps1").replace("LAB_DIR", &self.dir.display().to_string()).replace("NEW_INSTALLS", &new.join(","));
        print!("{}", powershell(&script));
        let _ = std::fs::remove_file(self.dir.join("installs-before.txt"));
        let _ = std::fs::remove_dir_all(self.dir.join("profile"));
        let _ = std::fs::remove_dir_all(self.dir.join("downloads"));
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.stop();
        self.clean();
    }
}

/// The installs of Firefox that this computer has known, by the hash of their folder.
fn installs() -> Vec<String> {
    let mut found = Vec::new();
    for dir in std::fs::read_dir(std::env::var("ProgramData").unwrap()).into_iter().flatten().flatten() {
        if dir.file_name().to_string_lossy().starts_with("Mozilla-") {
            let files = std::fs::read_dir(dir.path()).into_iter().flatten().flatten();
            found.extend(files.filter_map(|f| f.file_name().to_string_lossy().strip_prefix("UpdateLock-").map(String::from)));
        }
    }
    found
}

fn powershell(script: &str) -> String {
    let done = Command::new("powershell").args(["-NoProfile", "-Command", script]).output().expect("PowerShell");
    String::from_utf8_lossy(&done.stdout).into_owned()
}

fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

pub fn until(patience: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + patience;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct Window {
    handle: isize,
    pub title: String,
    /// The number of the agent that works in it, from 1.
    pub agent: Option<usize>,
    pub rect: (i32, i32, i32, i32),
    pub is_maximized: bool,
}

impl Window {
    /// Every window of a Firefox that is not hidden.
    fn all() -> Vec<Window> {
        unsafe extern "system" fn each(hwnd: HWND, found: LPARAM) -> BOOL {
            let mut class = [0u16; 32];
            let n = GetClassNameW(hwnd, &mut class) as usize;
            if String::from_utf16_lossy(&class[..n]) == "MozillaWindowClass" && IsWindowVisible(hwnd).as_bool() {
                (*(found.0 as *mut Vec<Window>)).push(Window::of(hwnd));
            }
            true.into()
        }
        let mut found: Vec<Window> = Vec::new();
        let _ = unsafe { EnumWindows(Some(each), LPARAM(&mut found as *mut _ as isize)) };
        found
    }

    fn of(hwnd: HWND) -> Window {
        let (mut title, mut r) = ([0u16; 300], RECT::default());
        unsafe {
            let n = GetWindowTextW(hwnd, &mut title) as usize;
            let _ = GetWindowRect(hwnd, &mut r);
            let mark = GetPropW(hwnd, w!("lazydog")).0 as usize;
            Window {
                handle: hwnd.0 as isize,
                title: String::from_utf16_lossy(&title[..n]),
                agent: (mark > 0).then_some(mark),
                rect: (r.left, r.top, r.right, r.bottom),
                is_maximized: IsZoomed(hwnd).as_bool(),
            }
        }
    }

    pub fn now(&self) -> Window {
        Window::of(self.hwnd())
    }

    fn hwnd(&self) -> HWND {
        HWND(self.handle as *mut _)
    }

    fn program(&self) -> String {
        let (mut pid, mut path, mut size) = (0, [0u16; 500], 500);
        unsafe {
            GetWindowThreadProcessId(self.hwnd(), Some(&mut pid));
            let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
            let _ = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut size);
            let _ = CloseHandle(process);
        }
        String::from_utf16_lossy(&path[..size as usize])
    }

    /// Not see-through, as while it opens, and not disabled, as beside the user's.
    pub fn is_whole(&self) -> bool {
        unsafe { GetWindowLongW(self.hwnd(), GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 == 0 && IsWindowEnabled(self.hwnd()).as_bool() }
    }

    pub fn close(&self) {
        let _ = unsafe { PostMessageW(Some(self.hwnd()), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }

    /// Puts it above the windows of other programs, without the focus.
    fn lift(&self) {
        for place in [HWND_TOPMOST, HWND_NOTOPMOST] {
            let _ = unsafe { SetWindowPos(self.hwnd(), Some(place), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
        }
    }

    pub fn minimize(&self) {
        let _ = unsafe { ShowWindow(self.hwnd(), SW_SHOWMINNOACTIVE) };
    }

    /// The window in front, of any program.
    pub fn in_front() -> Window {
        Window::of(unsafe { GetForegroundWindow() })
    }

    pub fn is_in_front(&self) -> bool {
        unsafe { GetForegroundWindow() == self.hwnd() }
    }

    /// Brings it to the front, as the user would with the taskbar.
    pub fn to_front(&self) {
        // Windows lets a program that has just made input do this.
        let input = INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: MOUSEEVENTF_MOVE, ..Default::default() } } };
        unsafe {
            let _ = ShowWindow(self.hwnd(), SW_SHOWNOACTIVATE);
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
            let _ = SetForegroundWindow(self.hwnd());
        }
        std::thread::sleep(Duration::from_millis(400));
        assert!(self.is_in_front(), "Windows did not give {:?} the front", self.title);
    }

    /// Clicks into the middle, for the cursor to blink in the user's page.
    pub fn click_middle(&self) {
        let (left, top, right, bottom) = self.now().rect;
        let at = LPARAM(((bottom - top) / 2) as isize * 65536 + ((right - left) / 2) as isize);
        for (message, button) in [(WM_LBUTTONDOWN, 1), (WM_LBUTTONUP, 0)] {
            let _ = unsafe { PostMessageW(Some(self.hwnd()), message, WPARAM(button), at) };
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// Moves the real mouse and types letters for as long as `goes_on`, as a user does, with a pause
/// after some letters. Returns how many it typed.
pub fn use_hands(types: bool, goes_on: impl Fn() -> bool) -> usize {
    let mouse = |dx| INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dwFlags: MOUSEEVENTF_MOVE, ..Default::default() } } };
    let key = |up| {
        let how = if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
        INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VK_A, dwFlags: how, ..Default::default() } } }
    };
    let send = |input| { unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) }; };
    let (mut beat, mut typed) = (0, 0);
    while goes_on() {
        send(mouse(if beat / 40 % 2 == 0 { 3 } else { -3 }));
        let is_pause = beat % 130 > 110;
        if types && !is_pause && beat % 10 == 0 {
            send(key(false));
            typed += 1;
        }
        if types && beat % 10 == 3 {
            send(key(true));
        }
        std::thread::sleep(Duration::from_millis(12));
        beat += 1;
    }
    send(key(true));
    typed
}

/// A small window of the test program: while it is in front, the user is not in Firefox.
pub fn other_program() -> Window {
    let (tell, told) = channel();
    std::thread::spawn(move || unsafe {
        let style = WS_POPUP | WS_VISIBLE | WS_BORDER;
        let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW, w!("STATIC"), w!(" The tests are running"), style, 10, 10, 190, 24, None, None, None, None).unwrap();
        tell.send(Window::of(hwnd)).unwrap();
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            DispatchMessageW(&message);
        }
    });
    told.recv().unwrap()
}

/// What can be pressed on the badge and the card of a server, in the order of `overlay::Key`.
#[derive(Clone, Copy)]
pub enum Key {
    Stop,
    Shield,
    Allow,
    No,
    Always,
}

/// The sheets of a server on the screen: one with the frame and the pointer, one with the badge.
pub fn marks(client: &Client) -> Vec<HWND> {
    unsafe extern "system" fn each(hwnd: HWND, search: LPARAM) -> BOOL {
        let (server, found) = &mut *(search.0 as *mut (u32, Vec<HWND>));
        let (mut class, mut pid) = ([0u16; 32], 0);
        let n = GetClassNameW(hwnd, &mut class) as usize;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == *server && String::from_utf16_lossy(&class[..n]) == "LazyDogSheet" && IsWindowVisible(hwnd).as_bool() {
            found.push(hwnd);
        }
        true.into()
    }
    let mut search = (client.pid(), Vec::new());
    let _ = unsafe { EnumWindows(Some(each), LPARAM(&mut search as *mut _ as isize)) };
    search.1
}

/// Presses a button of a server's badge or card, as soon as it is there. Returns whether it came.
pub fn press(client: &Client, key: Key) -> bool {
    let find = || {
        let place = |hwnd| unsafe { SendMessageW(hwnd, WM_APP + 1, Some(WPARAM(key as usize)), None) }.0;
        marks(client).into_iter().map(|hwnd| (hwnd, LPARAM(place(hwnd)))).find(|(_, at)| at.0 != 0)
    };
    if !until(Duration::from_secs(4), || find().is_some()) {
        return false;
    }
    // A card takes no answer in its first moment.
    std::thread::sleep(Duration::from_millis(if matches!(key, Key::Stop | Key::Shield) { 0 } else { 450 }));
    let Some((hwnd, at)) = find() else { return false };
    for (message, button) in [(WM_LBUTTONDOWN, 1), (WM_LBUTTONUP, 0)] {
        let _ = unsafe { PostMessageW(Some(hwnd), message, WPARAM(button), at) };
    }
    true
}

/// An empty desktop of Windows that the user goes to. When dropped, it closes and the user is back
/// where they were.
pub struct Desktop {
    before: usize,
}

impl Desktop {
    pub fn new() -> Desktop {
        let (before, count) = Desktop::now();
        Desktop::keys(VK_D);
        assert!(until(Duration::from_secs(4), || Desktop::now() == (count, count + 1)), "Windows opened no new desktop");
        std::thread::sleep(Duration::from_millis(700));
        Desktop { before }
    }

    /// Which desktop the user is on, and how many there are.
    pub fn now() -> (usize, usize) {
        let text = powershell(
            "$k = Get-ItemProperty 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\VirtualDesktops'; \
             ($k.VirtualDesktopIDs, $k.CurrentVirtualDesktop | % { ($_ | % { $_.ToString('x2') }) -join '' }) -join ' '",
        );
        let (all, current) = text.trim().split_once(' ').unwrap_or_default();
        (all.find(current).unwrap_or(0) / 32, all.len() / 32)
    }

    fn keys(last: VIRTUAL_KEY) {
        let key = |vk, up| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, ..Default::default() } },
        };
        let held = [VK_LCONTROL, VK_LWIN, last];
        let all: Vec<INPUT> = held.iter().map(|k| key(*k, false)).chain(held.iter().rev().map(|k| key(*k, true))).collect();
        unsafe { SendInput(&all, std::mem::size_of::<INPUT>() as i32) };
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        let (_, count) = Desktop::now();
        Desktop::keys(VK_F4);
        until(Duration::from_secs(4), || Desktop::now().1 < count);
        while Desktop::now().0 > self.before {
            Desktop::keys(VK_LEFT);
            std::thread::sleep(Duration::from_millis(700));
        }
    }
}

/// Who waits for the answer with which number.
type Waiting = Arc<Mutex<HashMap<u64, Sender<Value>>>>;

/// Talks to a server of its own, as Claude Code does.
pub struct Client {
    process: Mutex<Child>,
    input: Mutex<Option<(ChildStdin, u64)>>,
    waiting: Waiting,
}

impl Client {
    fn start(firefox: &str) -> Client {
        let exe = std::env::var("LAB_SERVER").unwrap_or_else(|_| env!("CARGO_BIN_EXE_lazydog").into());
        let mut process = Command::new(&exe).env("LAZYDOG_EXE", firefox).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap_or_else(|e| panic!("{exe}: {e}"));
        let (input, output) = (process.stdin.take().unwrap(), process.stdout.take().unwrap());
        let waiting = Waiting::default();
        let answers = waiting.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                let answer: Value = serde_json::from_str(&line).expect("an answer in JSON");
                if let Some(waits) = answer["id"].as_u64().and_then(|id| answers.lock().unwrap().remove(&id)) {
                    let _ = waits.send(answer);
                }
            }
            answers.lock().unwrap().clear();
        });
        let client = Client { process: Mutex::new(process), input: Mutex::new(Some((input, 0))), waiting };
        client.ask("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "tests", "version": "1" } }));
        client
    }

    pub fn pid(&self) -> u32 {
        self.process.lock().unwrap().id()
    }

    pub fn ask(&self, method: &str, params: Value) -> Value {
        let (tell, told) = channel();
        if let Some((input, last)) = self.input.lock().unwrap().as_mut() {
            *last += 1;
            self.waiting.lock().unwrap().insert(*last, tell);
            let _ = writeln!(input, "{}", json!({ "jsonrpc": "2.0", "id": *last, "method": method, "params": params }));
        }
        told.recv_timeout(Duration::from_secs(60)).unwrap_or(json!("NO ANSWER"))
    }

    /// The text that a call gives back.
    pub fn steps(&self, steps: Value) -> String {
        self.steps_as("", steps)
    }

    pub fn steps_as(&self, agent: &str, steps: Value) -> String {
        let answer = self.ask("tools/call", json!({ "name": "firefox", "arguments": { "steps": steps, "agent": agent } }));
        let Some(parts) = answer["result"]["content"].as_array() else { return answer.to_string() };
        parts.iter().map(|p| p["text"].as_str().unwrap_or("<picture>")).collect::<Vec<_>>().join("\n")
    }

    pub fn kill(&self) {
        let _ = self.process.lock().unwrap().kill();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.input.lock().unwrap().take();
        let mut process = self.process.lock().unwrap();
        if !until(Duration::from_secs(10), || process.try_wait().is_ok_and(|p| p.is_some())) {
            let _ = process.kill();
        }
    }
}
