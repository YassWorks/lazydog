//! Drag and drop without the real mouse.
//!
//! Windows runs a drag as a loop on the thread of the program that it starts from. The loop
//! learns from mouse messages where the mouse is, and a message that a program posts carries
//! the point that is written in it. So a drag goes wherever the messages posted to its loop say.

use std::cell::Cell;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{Interface, IUnknown, IUnknown_Vtbl, BOOL, GUID, HRESULT, HSTRING};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{IDataObject, DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::Shell::{BHID_DataObject, ILCreateFromPathW, ILFree, SHCreateDataObject, SHCreateShellItemArrayFromIDLists};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::win::{self, Result};

/// The window that a thread captures the mouse with for as long as its drag loop runs.
const LOOP_WINDOW: &str = "CLIPBRDWNDCLASS";
/// Time between two messages to a loop.
pub const BEAT: Duration = Duration::from_millis(9);
/// Messages at the target before the drop, and how long it may take to accept.
const DWELL: usize = 5;
const PATIENCE: Duration = Duration::from_millis(1500);

/// The window of the drag loop that a thread runs right now.
pub fn loop_of(thread: u32) -> Option<HWND> {
    win::capture_of(thread).filter(|h| win::class_of(*h) == LOOP_WINDOW)
}

/// Tells a drag loop that the mouse is at a point of the screen.
pub fn steer(window: HWND, at: (i32, i32)) -> Result<()> {
    win::queue(window, WM_MOUSEMOVE, 1, win::pack(at.0, at.1))
}

/// Lets go of what a drag loop holds, at a point of the screen, and waits for the loop to end.
/// The program is stuck in it until then, so one that goes on is cancelled.
pub fn drop_at(thread: u32, at: (i32, i32)) {
    let start = Instant::now();
    while let Some(window) = loop_of(thread).filter(|_| start.elapsed() < Duration::from_secs(4)) {
        let _ = if start.elapsed() < Duration::from_secs(2) {
            win::queue(window, WM_LBUTTONUP, 0, win::pack(at.0, at.1))
        } else {
            win::queue(window, WM_KEYDOWN, VK_ESCAPE.0 as usize, 1)
        };
        std::thread::sleep(BEAT);
    }
}

/// The object a drag loop asks how to go on. It lives on the stack of `run_loop`.
#[repr(C)]
struct Source {
    table: *const IDropSource_Vtbl,
    /// How many messages the loop got so far, and how many take it to the target.
    sent: Arc<AtomicUsize>,
    way: usize,
    /// The window it is for, and the point of the screen to let go at.
    target: (HWND, (i32, i32)),
    accepted: Cell<bool>,
    started: Instant,
}

unsafe extern "system" fn query(this: *mut c_void, id: *const GUID, out: *mut *mut c_void) -> HRESULT {
    let known = *id == IUnknown::IID || *id == IDropSource::IID;
    *out = if known { this } else { std::ptr::null_mut() };
    if known { S_OK } else { E_NOINTERFACE }
}

unsafe extern "system" fn count(_: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn go_on(this: *mut c_void, escaped: BOOL, _: MODIFIERKEYS_FLAGS) -> HRESULT {
    let source = &*this.cast::<Source>();
    let (window, (x, y)) = source.target;
    if source.sent.load(Ordering::Relaxed) > source.way + DWELL && source.accepted.get() {
        // Windows gives a drop to whatever lies there, and that can be the page of someone else.
        if win::lies_at(window, x, y) { DRAGDROP_S_DROP } else { DRAGDROP_S_CANCEL }
    } else if escaped.as_bool() || source.started.elapsed() > PATIENCE {
        DRAGDROP_S_CANCEL
    } else {
        S_OK
    }
}

unsafe extern "system" fn feedback(this: *mut c_void, effect: DROPEFFECT) -> HRESULT {
    (*this.cast::<Source>()).accepted.set(effect.0 & DROPEFFECT_COPY.0 != 0);
    S_OK
}

static SOURCE: IDropSource_Vtbl = IDropSource_Vtbl {
    base__: IUnknown_Vtbl { QueryInterface: query, AddRef: count, Release: count },
    QueryContinueDrag: go_on,
    GiveFeedback: feedback,
};

/// What a drag carries.
pub enum Cargo {
    Files(Vec<String>),
    Text(String),
}

impl Cargo {
    unsafe fn object(&self) -> windows::core::Result<IDataObject> {
        match self {
            Cargo::Files(files) => {
                let ids: Vec<_> = files.iter().map(|f| ILCreateFromPathW(&HSTRING::from(f.as_str())).cast_const()).collect();
                let object = SHCreateShellItemArrayFromIDLists(&ids).and_then(|items| items.BindToHandler(None, &BHID_DataObject));
                ids.iter().for_each(|id| ILFree(Some(*id)));
                object
            }
            Cargo::Text(text) => {
                let text: Vec<u16> = text.replace("\r\n", "\n").replace('\n', "\r\n").encode_utf16().chain([0]).collect();
                let memory = GlobalAlloc(GMEM_MOVEABLE, text.len() * 2)?;
                std::ptr::copy_nonoverlapping(text.as_ptr(), GlobalLock(memory).cast(), text.len());
                let _ = GlobalUnlock(memory);
                let object: IDataObject = SHCreateDataObject(None, None, None)?;
                let tymed = TYMED_HGLOBAL.0 as u32;
                let format = FORMATETC { cfFormat: CF_UNICODETEXT.0, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed };
                let medium = STGMEDIUM { tymed, u: STGMEDIUM_0 { hGlobal: memory }, pUnkForRelease: ManuallyDrop::new(None) };
                object.SetData(&format, &medium, true)?;
                Ok(object)
            }
        }
    }
}

/// Runs a drag on this thread until the messages it gets have taken it to its end.
fn run_loop(cargo: &Cargo, sent: Arc<AtomicUsize>, way: usize, target: (HWND, (i32, i32))) -> Result<bool> {
    let failed = |e: windows::core::Error| format!("Windows could not start the drag: {}", e.message());
    unsafe {
        OleInitialize(None).map_err(failed)?;
        let outcome = cargo.object().map(|data| {
            let source = Source { table: &SOURCE, sent, way, target, accepted: Cell::new(false), started: Instant::now() };
            let this = std::ptr::from_ref(&source).cast_mut().cast::<c_void>();
            let mut effect = DROPEFFECT_NONE;
            // With copying as the only choice, Firefox does not open files dropped beside a target.
            DoDragDrop(&data, IDropSource::from_raw_borrowed(&this), DROPEFFECT_COPY, &mut effect)
        });
        OleUninitialize();
        match outcome.map_err(failed)? {
            DRAGDROP_S_DROP => Ok(true),
            DRAGDROP_S_CANCEL => Ok(false),
            other => Err(failed(other.into())),
        }
    }
}

/// Drags something from outside along a path of screen points and drops it at its end, if that
/// shows the window it is for. Returns whether that took it.
pub fn drop(onto: HWND, path: &[(i32, i32)], cargo: &Cargo) -> Result<bool> {
    let sent = Arc::new(AtomicUsize::new(0));
    let finished = AtomicBool::new(false);
    let (tell, told) = std::sync::mpsc::channel();
    let (last, onto) = (path[path.len() - 1], onto.0 as isize);
    std::thread::scope(|scope| {
        let runner = scope.spawn(|| {
            let _ = tell.send(unsafe { GetCurrentThreadId() });
            let done = run_loop(cargo, sent.clone(), path.len(), (HWND(onto as *mut _), last));
            finished.store(true, Ordering::Relaxed);
            done
        });
        let thread = told.recv().map_err(|e| e.to_string())?;
        while !finished.load(Ordering::Relaxed) {
            if let Some(window) = loop_of(thread) {
                let step = sent.load(Ordering::Relaxed);
                let _ = steer(window, path[step.min(path.len() - 1)]);
                sent.store(step + 1, Ordering::Relaxed);
            }
            std::thread::sleep(BEAT);
        }
        runner.join().unwrap_or_else(|_| Err("the drag stopped half way".into()))
    })
}
