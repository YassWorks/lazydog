//! The steps Claude can take, and the window it takes them in.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use regex_lite::{Regex, RegexBuilder};
use serde_json::{Map, Value};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{VIRTUAL_KEY, VK_CONTROL, VK_DELETE, VK_F5, VK_LCONTROL, VK_RETURN, VK_SPACE};
use windows::Win32::UI::WindowsAndMessaging::HWND_NOTOPMOST;

use crate::date::Moment;
use crate::drag::{self, Cargo};
use crate::overlay::{Overlay, Signals, ASKS};
use crate::page::{self, cut, quoted, Element, Meets, Node, Refs, Target, Uia};
use crate::paint::{self, Question};
use crate::risk::{self, Risk};
use crate::win::{self, Absence, Behind, Button, Chord, Focus, LineBreak, Result, Shield, Slot, Toil, Turn};

#[derive(Clone, Copy, PartialEq)]
enum Pin {
    Never,
    Working,
    Always,
}

/// Width and height, then left and top when given.
type Geometry = (i32, i32, Option<(i32, i32)>);

pub struct Config {
    /// Size and place of Claude's window: width, height, then left and top when given.
    window: Option<Geometry>,
    pin: Pin,
    keep_window: bool,
    profile: Option<String>,
    pointer: bool,
}

impl Config {
    pub fn from_env() -> Config {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let off = |v: String| is_off(&v);
        Config {
            window: var("LAZYDOG_WINDOW").and_then(|v| parse_geometry(&v)),
            pin: match var("LAZYDOG_PIN").map(|v| v.to_lowercase()).as_deref() {
                Some("always") => Pin::Always,
                Some("never" | "off" | "0" | "no" | "false") => Pin::Never,
                _ => Pin::Working,
            },
            keep_window: var("LAZYDOG_KEEP_WINDOW").is_some_and(|v| !off(v)),
            profile: var("LAZYDOG_PROFILE"),
            pointer: !var("LAZYDOG_POINTER").is_some_and(off),
        }
    }
}

/// Whether a setting says no.
pub fn is_off(value: &str) -> bool {
    matches!(value.trim().to_lowercase().as_str(), "0" | "off" | "no" | "false" | "never")
}

/// `1200x800` or `1200x800+40+40`.
fn parse_geometry(text: &str) -> Option<Geometry> {
    let mut parts = text.trim().split('+');
    let (w, h) = parts.next()?.split_once(['x', 'X'])?;
    let (w, h) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    let place = match (parts.next(), parts.next()) {
        (Some(x), Some(y)) => Some((x.trim().parse().ok()?, y.trim().parse().ok()?)),
        _ => None,
    };
    (w >= 300 && h >= 200).then_some((w, h, place))
}

/// What a tool call gives back.
#[derive(Default)]
pub struct Reply {
    pub text: String,
    pub pictures: Vec<Vec<u8>>,
    pub failed: bool,
    /// The agent is done and its window closed.
    pub closed: bool,
}

struct Step<'a> {
    op: String,
    args: Vec<&'a Value>,
    opts: Option<&'a Map<String, Value>>,
}

impl<'a> Step<'a> {
    fn parse(raw: &'a Value) -> Result<Step<'a>> {
        match raw {
            Value::String(op) => Ok(Step { op: op.trim().to_lowercase(), args: vec![], opts: None }),
            Value::Array(items) => {
                let op = items.first().and_then(Value::as_str).ok_or("a step starts with its name, like [\"click\",\"Save\"]")?;
                let mut args: Vec<&Value> = items[1..].iter().collect();
                let opts = match args.last() {
                    Some(Value::Object(o)) => {
                        args.pop();
                        Some(o)
                    }
                    _ => None,
                };
                Ok(Step { op: op.trim().to_lowercase(), args, opts })
            }
            _ => Err("a step is a word like \"see\" or a list like [\"click\",\"Save\"]".into()),
        }
    }

    fn maybe(&self, i: usize) -> Option<String> {
        match self.args.get(i)? {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }

    fn text(&self, i: usize, what: &str) -> Result<String> {
        self.maybe(i).ok_or_else(|| format!("{} needs {what}", self.op))
    }

    fn number(&self, i: usize) -> Option<f64> {
        match self.args.get(i)? {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    fn opt(&self, key: &str) -> Option<&'a Value> {
        self.opts?.get(key)
    }

    fn opt_str(&self, key: &str) -> Option<&'a str> {
        self.opt(key)?.as_str()
    }

    fn opt_num(&self, key: &str) -> Option<f64> {
        self.opt(key)?.as_f64()
    }

    fn flag(&self, key: &str) -> bool {
        self.opt(key).is_some_and(|v| v.as_bool().unwrap_or(false))
    }
}

/// What a step did, to decide whether the page must be looked at afterwards.
#[derive(PartialEq)]
enum Did {
    Read,
    Saw,
    Acted,
    /// Told the user something, which leaves the page as it is.
    Told,
}

struct Hit {
    el: Element,
    role: &'static str,
    name: String,
}

impl Hit {
    fn label(&self) -> String {
        if self.name.is_empty() { self.role.into() } else { format!("{} {}", self.role, quoted(&cut(&self.name, 60))) }
    }
}

/// The address of a page and the identity of its document, which a reload changes too.
type Visit = (String, Vec<i32>);

/// The page that a click, a key or a choice may send the tab away from.
struct Leaving {
    page: Visit,
    tab: Option<Element>,
    /// It was still loading itself.
    loading: bool,
    /// A link was clicked that leads to another address.
    expects: bool,
    at: Instant,
}

/// A click: what the user is shown meanwhile, the button, how often, and the keys held.
struct Press<'a> {
    doing: &'a str,
    detail: &'a str,
    button: Button,
    count: u32,
    mods: &'a [(VIRTUAL_KEY, VIRTUAL_KEY)],
}

impl<'a> Press<'a> {
    fn once(doing: &'a str, detail: &'a str) -> Press<'a> {
        Press { doing, detail, button: Button::Left, count: 1, mods: &[] }
    }
}

/// Something with a risk that the user allowed, and the page as it was then.
struct Allowed {
    label: String,
    risk: Risk,
    at: Instant,
    page: Visit,
    /// What else on it carried a risk, and the texts that spoke of one.
    others: Vec<Vec<i32>>,
    questions: Vec<String>,
    /// The page can still ask back, as with "Really delete it?". That needs no second question.
    may_ask_back: bool,
}

/// How a text gets into a field that Firefox does not set by itself.
#[derive(PartialEq)]
enum Way {
    Type,
    Drop,
}

/// A field that was filled with a text, on the page with this address.
struct Filled {
    el: Element,
    name: String,
    text: String,
    page: String,
}

/// What Firefox calls out of view on a page although it is not, see `Uia::unseen`.
#[derive(Default)]
struct Faded {
    /// The document this is about.
    page: Vec<i32>,
    /// The boxes that were see-through at some time, like a dialog before it opens.
    dim: Vec<Vec<i32>>,
    /// Those that show now, and tooltips.
    shown: Vec<Element>,
    /// The one of them that the last click fell on instead of what lies below.
    over: Option<Element>,
    /// The boxes around what was clicked last.
    around: Vec<Vec<i32>>,
}

/// A picture of the page: where its top left corner is on the screen, its scale and its size.
struct Taken {
    left: i32,
    top: i32,
    scale: f32,
    size: (usize, usize),
}

pub struct Session {
    uia: Uia,
    overlay: Overlay,
    signals: Arc<Signals>,
    /// Set when the client takes the running call back.
    cancelled: Arc<AtomicBool>,
    /// When Claude was last told that the user pressed Stop.
    stopped: Option<Instant>,
    slot: Slot,
    cfg: Config,
    profile: Option<String>,
    /// The window Claude opened for itself.
    own: Option<HWND>,
    /// Windows that opened after something Claude did, like pop-ups. They are Claude's as well.
    guests: Vec<HWND>,
    /// The windows of this Firefox that were there before Claude acted.
    known: Vec<HWND>,
    /// When Claude last did something that can open a window, and the user's last press then.
    acted: Option<(Instant, u32)>,
    /// The last click was on what may open a dialog of Windows, which takes a while.
    opens: bool,
    /// The last link or address did not lead away from the page, as when it is a download.
    stayed: bool,
    /// The text of the page before the click on such a thing.
    before: Option<String>,
    /// The downloads and questions of Firefox that Claude knows of.
    told: Vec<Vec<i32>>,
    /// The window the steps act in: one of Claude's, or one of the user's.
    target: Option<HWND>,
    /// What the user last had in front, other than the window of an agent.
    front: Option<HWND>,
    focus: Focus,
    panel: Option<Element>,
    /// The toolbar that holds the stop button, kept to ask cheaply whether a page is loading.
    toolbar: Option<Element>,
    refs: Refs,
    last: Vec<Vec<String>>,
    /// The page when it was last seen to hold still.
    rested: Option<(Instant, Vec<Vec<String>>)>,
    /// A click was made and the page has not been read since.
    unsettled: bool,
    /// A step acted and the page has not been read since: a reading now could be stale.
    dirty: bool,
    /// How much the page works since the last step that acted.
    toil: Option<Toil>,
    /// The processes that worked hard already before that step.
    loud: Option<Vec<u32>>,
    /// The processes of pages that were stuck in a script when last looked at.
    hangs: Vec<u32>,
    /// Set by a step that can lead to another page, until that is waited for.
    leaving: Option<Leaving>,
    /// The last page opened in a tab of its own, which Claude has not been told yet.
    in_new_tab: bool,
    /// When the page last changed its address by itself.
    swapped: Option<Instant>,
    /// When a new page came that nothing was done on yet.
    young: Option<Instant>,
    last_page: String,
    faded: Faded,
    /// The fields filled since anything else was done.
    filled: Vec<Filled>,
    /// The last yes of the user, and whether this step has it.
    allowed: Option<Allowed>,
    agreed: bool,
    /// The user said no, or nothing, so the steps end here.
    refused: bool,
    /// The step that runs needs the page, so it ends when the user goes to another desktop.
    needs_page: bool,
    /// The steps end here because of that.
    paused: bool,
    /// The user's last press when the call began, or when they answered a question of it.
    input: u32,
    picture: Option<Taken>,
    /// Claude's pointer has entered the window in the way that makes hovers last.
    entered: bool,
    /// The real mouse was over the window when last looked at.
    under_cursor: bool,
    /// Where the pointer rests, as a point of the screen, and whether it keeps something open.
    rests: Option<(i32, i32)>,
    hovering: bool,
    held: Option<Held>,
    /// Held during a step that acts, and a moment longer: a new tab or page may come late.
    behind: Option<Behind>,
}

/// Keeps a hover open while Claude works with it: from other agents, and from the real mouse
/// where it rests.
struct Held {
    _turn: Turn,
    _shield: Shield,
    since: Instant,
}

impl Held {
    fn new(hwnd: HWND) -> Result<Held> {
        Ok(Held { _turn: Turn::take(hwnd)?, _shield: Shield::against_mouse(hwnd, None), since: Instant::now() })
    }
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn err(e: windows::core::Error) -> String {
    format!("Firefox did not answer ({})", e.message().trim())
}

fn regex(pattern: &str) -> Result<Regex> {
    RegexBuilder::new(pattern).case_insensitive(true).build().map_err(|e| format!("bad pattern {pattern:?}: {e}"))
}

/// The things whose title holds a text, or else fits it as a pattern.
fn titled<T>(all: Vec<T>, title: impl Fn(&T) -> String, want: &str) -> Vec<T> {
    let plain = want.trim().to_lowercase();
    if plain.is_empty() {
        return Vec::new();
    }
    let (with, without): (Vec<T>, Vec<T>) = all.into_iter().partition(|t| title(t).to_lowercase().contains(&plain));
    let Some(re) = regex(want).ok().filter(|_| with.is_empty()) else { return with };
    without.into_iter().filter(|t| re.is_match(&title(t))).collect()
}

/// The names in a step's values: texts and numbers, alone or in a list.
fn choices(values: &[&Value]) -> Vec<String> {
    let one = |v: &Value| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    values.iter().flat_map(|v| v.as_array().map_or_else(|| vec![*v], |a| a.iter().collect())).filter_map(one).collect()
}

/// The parts of a colour like `#ff8800`.
fn colour(text: &str) -> Option<[u8; 3]> {
    let digits = text.trim().strip_prefix('#').filter(|d| d.len() == 6 && d.is_ascii())?;
    let part = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).ok();
    Some([part(0)?, part(2)?, part(4)?])
}

/// An address without the place on the page.
fn bare(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

/// Whether there is nothing to read in the text of a page. Firefox puts this sign into it for a
/// picture, a frame or an empty box.
fn has_no_text(text: &str) -> bool {
    text.chars().all(|c| c.is_whitespace() || c == '\u{fffc}')
}

/// Whether a page has other content than before: more than a third of its words went away.
fn is_other_text(before: &str, now: &str) -> bool {
    let words = |text: &'_ str| text.split_whitespace().map(String::from).collect::<HashSet<String>>();
    let (before, now) = (words(before), words(now));
    before.intersection(&now).count() * 3 < before.len() * 2
}

fn which_shows(text: &str) -> String {
    format!("which shows {}", quoted(&cut(text, 80)))
}

/// What a value says about a box to tick, if it says anything.
fn on_or_off(value: &str) -> Option<bool> {
    match value.trim().to_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Some(true),
        "false" | "off" | "no" | "0" | "" => Some(false),
        _ => None,
    }
}

/// The texts of a page that speak of a risk.
fn questions(nodes: &[Node]) -> impl Iterator<Item = &String> {
    nodes.iter().filter(|n| n.role.is_none() && n.kind != UIA_DocumentControlTypeId.0 && risk::in_question(&n.name).is_some()).map(|n| &n.name)
}

/// Takes the elements that `is_it` picks out of a reading, with everything below them.
fn drop_parts(nodes: &mut Vec<Node>, is_it: impl Fn(&Node) -> bool) {
    let mut under: Option<usize> = None;
    nodes.retain(|n| {
        under = under.filter(|depth| n.depth > *depth).or_else(|| is_it(n).then_some(n.depth));
        under.is_none()
    });
}

fn centre(r: &RECT) -> (i32, i32) {
    ((r.left + r.right) / 2, (r.top + r.bottom) / 2)
}

/// Where a point of an element is now that was in `r` before. Some things move by themselves.
fn moved_along((x, y): (i32, i32), el: &Element, r: &RECT) -> (i32, i32) {
    let now = page::rect_now(el).filter(|now| now.right > now.left).unwrap_or(*r);
    (x + now.left - r.left, y + now.top - r.top)
}

fn inside(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

const NO_WINDOW: &str = "Claude has no window yet. Open one with [\"go\",\"https://…\"], or work in one the user has open with [\"use\",\"part of its title\"] (\"windows\" lists them)";

const CLOSED: &str = "the window was closed, maybe by the user. Open a new one with go only if the task still needs it";

/// Steps that do something to what is on the page.
const USES_THE_PAGE: &[&str] = &["click", "hover", "fill", "form", "select", "type", "key", "drag", "upload", "mouse"];

const GONE: &str = "went away just before it was clicked";

const EMPTY: &str = "nothing to read: the page is empty or still loading";

const HANGS: &str = "the page is stuck in a script of its own and shows nothing new until that ends. What was done before may still come of it: do not do it again, but wait for a text or see";

const STOPPED: &str = "the USER PRESSED STOP on the window. That is a no to what you were doing: do not repeat it, finish it or reach the same goal another way, with this or any other tool. Ask the user now what they want, and wait for their answer";

const REFUSED: &str = "the USER SAID NO on the window. Do not repeat it, or reach the same another way, with this or any other tool. Ask them now what they want instead";

/// Why nothing on the page can be used while a question lies over it.
fn first_answer(question: &[Node]) -> String {
    let texts: Vec<&str> = question.iter().filter(|n| n.role.is_none() && n.leaf && !n.in_control && !n.name.is_empty()).map(|n| n.name.as_str()).collect();
    let buttons: Vec<String> = question.iter().filter(|n| n.role == Some("button")).map(|n| quoted(&n.name)).collect();
    format!("the page waits for an answer to {} first: press {}", quoted(&cut(&texts.join(" "), 200)), buttons.join(" or "))
}

/// Why the work cannot go on while the user is away.
fn now(why: Absence) -> String {
    let what = match why {
        Absence::Elsewhere => "is on another desktop of Windows",
        Absence::Locked => "locked the screen",
    };
    format!("the user {what}, and Firefox puts this window to sleep meanwhile")
}

/// The same once they are back.
fn past(why: Absence) -> &'static str {
    match why {
        Absence::Elsewhere => "the user was on another desktop of Windows",
        Absence::Locked => "the user had locked the screen",
    }
}

/// How long a question to the user stays on the window, and a call waits for them to come back to it.
const PATIENCE: Duration = Duration::from_secs(120);

/// Steps that need nothing from the page of the window in use.
const LOOKS_ELSEWHERE: &[&str] = &["say", "sleep", "done", "windows", "use", "window", "profiles", "profile"];
/// Steps that can be done again without harm.
const REPEATS: &[&str] = &["see", "read", "links", "wait", "gone", "url", "tabs", "shot", "go", "hover"];

impl Session {
    /// `agent` is the name of one of several agents, or empty.
    pub fn new(agent: &str) -> Result<Session> {
        let cfg = Config::from_env();
        let uia = Uia::new().map_err(|e| format!("Windows UI Automation is not available: {}", e.message()))?;
        let slot = Slot::claim();
        let label = match (agent, slot.number) {
            ("", 0) => "Claude".into(),
            ("", n) => format!("Claude {}", n + 1),
            _ => cut(agent, 20),
        };
        let signals = Arc::new(Signals::default());
        Ok(Session {
            uia,
            overlay: Overlay::start(slot.number, label, signals.clone(), !cfg.pointer),
            signals,
            cancelled: Arc::default(),
            stopped: None,
            slot,
            profile: cfg.profile.clone(),
            cfg,
            own: None,
            guests: Vec::new(),
            known: Vec::new(),
            acted: None,
            opens: false,
            stayed: false,
            before: None,
            told: Vec::new(),
            target: None,
            front: None,
            focus: Focus::new(),
            panel: None,
            toolbar: None,
            refs: Refs::default(),
            last: Vec::new(),
            rested: None,
            unsettled: false,
            dirty: false,
            toil: None,
            loud: None,
            hangs: Vec::new(),
            leaving: None,
            in_new_tab: false,
            swapped: None,
            young: None,
            last_page: String::new(),
            faded: Faded::default(),
            filled: Vec::new(),
            allowed: None,
            agreed: false,
            refused: false,
            needs_page: false,
            paused: false,
            input: 0,
            picture: None,
            entered: false,
            under_cursor: false,
            rests: None,
            hovering: false,
            held: None,
            behind: None,
        })
    }

    /// Called when the server stops: nothing of Claude's stays on the screen.
    pub fn finish(&mut self) {
        self.let_go();
        if self.cfg.keep_window {
            if let Some(own) = self.own.take().filter(|h| win::is_open(*h)) {
                win::place(own, None, Some(HWND_NOTOPMOST));
            }
        } else {
            self.close_all();
        }
    }

    /// Closes every window that is Claude's.
    fn close_all(&mut self) {
        for hwnd in self.guests.drain(..).chain(self.own.take()).filter(|h| win::is_open(*h)) {
            win::close(hwnd);
        }
        self.target = self.target.filter(|h| win::is_open(*h));
    }

    /// Whether a window is Claude's own, or opened by something Claude did.
    fn is_mine(&self, hwnd: HWND) -> bool {
        self.own == Some(hwnd) || self.guests.contains(&hwnd)
    }

    /// Lets the other agents go on after a call that broke off.
    pub fn release(&mut self) {
        (self.held, self.behind) = (None, None);
        self.overlay.busy(false);
    }

    /// Takes the pointer and all marks off the window in use.
    fn let_go(&mut self) {
        self.overlay.rest();
        (self.rests, self.hovering, self.held) = (None, false, None);
        if let Some(target) = self.target.filter(|h| win::is_open(*h)) {
            if std::mem::take(&mut self.entered) {
                let _turn = Turn::take(target);
                win::leave(target);
            }
            if !self.is_mine(target) {
                win::mark(target, None);
            }
        }
    }

    /// Why the work must not go on, when the user or the client said so.
    fn stopped(&self) -> Result<()> {
        if self.signals.stop.load(Ordering::Relaxed) {
            return Err(STOPPED.into());
        }
        if self.cancelled.load(Ordering::Relaxed) {
            return Err("the call was cancelled".into());
        }
        Ok(())
    }

    /// The same, or that the page the step needs went to sleep.
    fn halted(&self) -> Result<()> {
        self.stopped()?;
        let Some(why) = self.absence().filter(|_| self.needs_page) else { return Ok(()) };
        *self.signals.away.lock().unwrap() = Some(why);
        Err(now(why))
    }

    fn absence(&self) -> Option<Absence> {
        self.target.and_then(win::absence)
    }

    /// Whether the page slept since this was last asked, and why.
    fn slept(&self) -> Option<Absence> {
        self.signals.away.lock().unwrap().take().or(self.absence())
    }

    /// Waits while the user cannot see the window. Returns a line about it, if that was so. When it
    /// takes too long it fails, with `paused` set.
    fn sit_out(&mut self, when: &str) -> Result<Option<String>> {
        const WAKES: u64 = 300;
        let Some(mut why) = self.absence() else {
            // Back since a moment ago: the page is only waking up.
            if self.slept().is_some() {
                sleep(WAKES);
            }
            return Ok(None);
        };
        let (start, hwnd) = (Instant::now(), self.hwnd()?);
        (self.held, self.behind) = (None, None);
        self.focus.give_back();
        win::light_up(hwnd);
        while let Some(still) = self.absence() {
            why = still;
            self.stopped()?;
            self.hwnd()?;
            if start.elapsed() > PATIENCE {
                self.paused = true;
                return Err(now(why));
            }
            sleep(50);
        }
        win::stop_flashing(hwnd);
        self.wake();
        sleep(WAKES);
        self.slept();
        (self.entered, self.dirty, self.rested) = (false, true, None);
        Ok(Some(format!("(paused {when} for {} s: {}. They are back, and the work goes on)\n", start.elapsed().as_secs().max(1), past(why))))
    }

    /// Says why the steps end at a pause, and what Claude is to do about it.
    fn held_up(why: &str, state: &str) -> String {
        format!("{why}. {state} This is no Stop and no mistake: do nothing else, and try no other way. Wait for them by calling again: that call holds until they are back. If it pauses too, tell them that you wait for them to come back to this window, and end your turn")
    }

    /// Does a step, and does not trust it when the page went to sleep meanwhile.
    fn attempt(&mut self, n: usize, step: &Step, reply: &mut Reply) -> Result<Did> {
        if LOOKS_ELSEWHERE.contains(&step.op.as_str()) {
            return self.step(step, reply);
        }
        loop {
            let when = format!("before step {n}");
            match self.sit_out(&when) {
                // Once is enough for a user who goes back and forth.
                Ok(note) => note.filter(|_| !reply.text.contains(&format!("(paused {when} "))).iter().for_each(|note| reply.text.push_str(note)),
                Err(why) if self.paused => return Err(Session::held_up(&why, "This step was not done, nor any after it. Send them again when you call.")),
                Err(why) => return Err(why),
            }
            let before = (reply.text.len(), reply.pictures.len());
            self.needs_page = true;
            let done = self.step(step, reply);
            self.needs_page = false;
            let Some(slept) = self.slept() else { return done };
            if self.paused || self.refused || self.stopped().is_err() || self.hwnd().is_err() {
                return done;
            }
            if REPEATS.contains(&step.op.as_str()) {
                reply.text.truncate(before.0);
                reply.pictures.truncate(before.1);
                continue;
            }
            return Err(match self.sit_out("") {
                Ok(_) => {
                    self.paused = true;
                    format!("{} while this step ran, and Firefox puts this window to sleep then: it may have worked or not. No step after it was done. They are back now, and this is no Stop: look at what changed below, do this step again only if it did not work, then go on", past(slept))
                }
                Err(why) if self.paused => Session::held_up(&why, "It fell asleep while this step ran, which may have worked or not. No step after it was done. Start the next call with \"see\", and do this step again only if it did not work."),
                Err(why) => why,
            });
        }
    }

    /// Says what the steps changed, once the user can see it.
    fn report_awake(&mut self, out: &mut String) -> Result<bool> {
        loop {
            out.push_str(&self.sit_out("after the last step")?.unwrap_or_default());
            let (from, last, last_page) = (out.len(), self.last.clone(), self.last_page.clone());
            let changed = self.report(out);
            if self.slept().is_none() || self.stopped().is_err() {
                return changed;
            }
            out.truncate(from);
            (self.last, self.last_page) = (last, last_page);
        }
    }

    /// Runs steps in order until one fails, the user presses Stop or `cancelled` is set.
    pub fn run(&mut self, steps: &[Value], cancelled: Arc<AtomicBool>) -> Reply {
        // No user has answered that fast: this call was on its way before Claude heard of the Stop.
        if self.stopped.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
            self.stopped = Some(Instant::now());
            return Reply { text: format!("STOPPED before step 1, nothing was done: {STOPPED}\n"), failed: true, ..Default::default() };
        }
        let began = Instant::now();
        let mut reply = Reply::default();
        let mut last = Did::Read;
        let front = win::foreground();
        self.input = win::last_press();
        self.front = front.filter(|h| win::agent_in(*h).is_none()).or(self.front);
        self.cancelled = cancelled;
        (self.refused, self.paused) = (false, false);
        self.refs.next_call();
        self.come_back(&mut reply.text);
        if self.target.is_some_and(|t| !win::is_open(t)) {
            reply.text.push_str("the window in use was closed after the last call, maybe by the user\n");
        }
        self.wake();
        self.overlay.busy(true);
        self.look_around(Duration::ZERO, &mut reply.text);
        for (i, raw) in steps.iter().enumerate() {
            let step = Step::parse(raw);
            let optional = step.as_ref().is_ok_and(|s| s.flag("maybe"));
            self.come_back(&mut reply.text);
            self.refill(&mut reply.text);
            if i == 0 {
                self.look_for_hang();
            }
            let done = self.halted().and(step).and_then(|step| self.attempt(i + 1, &step, &mut reply)).and_then(|did| self.halted().map(|_| did));
            if !self.hovering {
                self.held = None;
            }
            match done {
                Ok(Did::Told) => {}
                Ok(did) => {
                    if did == Did::Acted {
                        self.dirty = true;
                        self.look_for_hang();
                        self.loud = self.toil.as_ref().map(|toil| toil.busy(30));
                        self.toil = self.target.map(Toil::from_now);
                    }
                    last = did;
                }
                Err(why) if optional && !self.refused && !self.paused && self.halted().is_ok() => {
                    reply.text.push_str(&format!("skipped {}: {why}\n", cut(&raw.to_string(), 200)));
                }
                Err(why) => {
                    let word = if self.paused { "PAUSED" } else { "STOPPED" };
                    let is_closed = self.stopped().is_ok() && self.target.is_some_and(|t| !win::is_open(t));
                    let why = if is_closed { CLOSED.into() } else { why };
                    reply.text.push_str(&format!("{word} at step {} {}: {why}\n", i + 1, cut(&raw.to_string(), 200)));
                    reply.failed = !self.paused;
                    last = Did::Acted;
                    break;
                }
            }
        }
        self.come_back(&mut reply.text);
        if self.halted().is_ok() && self.target.is_some_and(win::is_open) && !(self.paused && self.absence().is_some()) {
            // Something that comes up beside the page can take longer than a change on it.
            let mut changed = true;
            if last == Did::Acted {
                changed = self.report_awake(&mut reply.text).unwrap_or_else(|why| {
                    reply.text.push_str(&if self.paused {
                        format!("PAUSED after the last step: {}\n", Session::held_up(&why, "What the steps changed cannot be read yet. Start the next call with \"see\"."))
                    } else {
                        format!("(the page could not be read: {why})\n")
                    });
                    true
                });
            }
            if let Some((at, _)) = self.acted.filter(|(at, _)| *at > began) {
                // Firefox asks nothing in a window without the focus, which goes back to the user's
                // below.
                let beside = self.target.is_some_and(|h| win::users_window_beside(h).is_some());
                let idle = self.before.take().is_none_or(|before| self.page_text() == Some(before));
                let more = |ms: u64| ms.saturating_sub(at.elapsed().as_millis() as u64);
                let patience = Duration::from_millis(match changed {
                    _ if self.stayed || self.opens && idle => 900,
                    false => more(500),
                    true if beside => more(250),
                    true => 0,
                });
                let before = reply.text.len();
                self.look_around(patience, &mut reply.text);
                // Firefox opens no panel for a download that follows close on another, or while
                // the user is in another of its windows.
                if self.stayed && idle && reply.text.len() == before {
                    reply.text.push_str("this led to no other page so far: that one may be slow, or it was a download\n");
                }
            }
            if self.target.is_some_and(|h| self.is_mine(h) && win::fills_screen(h)) {
                reply.text.push_str("(the page covers the user's whole screen now: [\"key\",\"Escape\"] ends that, as soon as you do not need it)\n");
            }
        }
        self.focus.give_back();
        (self.opens, self.stayed) = (false, false);
        self.filled.clear();
        self.overlay.busy(false);
        (self.held, self.behind) = (None, None);
        if let Err(why) = self.halted() {
            if !reply.failed {
                reply.text.push_str(&format!("STOPPED after the last step: {why}\n"));
                reply.failed = true;
            }
            if self.signals.stop.swap(false, Ordering::Relaxed) {
                self.stopped = Some(Instant::now());
            }
            self.overlay.rest();
            return reply;
        }
        if steps.is_empty() {
            reply.text.push_str("no steps given\n");
        }
        if win::last_press() == self.input {
            self.give_front_back(front);
        }
        if let Some(target) = self.target.filter(|_| !self.paused) {
            win::stop_flashing(target);
        }
        reply
    }

    /// Firefox sometimes steps forward by itself, as when it opens a window. The window that the
    /// user was in gets the front back then. `before` is what was in front before the work, and the
    /// user may have come to it in the middle of the call.
    fn give_front_back(&self, before: Option<HWND>) {
        let is_users = |h: &HWND| win::agent_in(*h).is_none();
        let now = win::foreground();
        if now != before && now.is_some_and(|h| !is_users(&h)) {
            win::give_back(before.filter(is_users).or(self.front));
        }
    }

    /// A pop-up often closes by itself when it is done: the work goes on in Claude's own window.
    fn come_back(&mut self, out: &mut String) {
        self.guests.retain(|h| win::is_open(*h));
        let gone = self.target.is_some_and(|t| !win::is_open(t) && Some(t) != self.own);
        if let Some(own) = self.own.filter(|h| gone && win::is_open(*h)) {
            self.switch_to(own);
            out.push_str("that window closed: back in Claude's own\n");
        }
    }

    /// Shows the frame and the pointer again, and lifts Claude's own window into view.
    fn wake(&mut self) {
        if let Some(own) = self.own.filter(|h| !win::is_open(*h)) {
            if self.target == Some(own) {
                self.target = None;
            }
            self.own = None;
        }
        let Some(target) = self.target.filter(|h| win::is_open(*h)) else {
            self.target = None;
            self.panel = None;
            return;
        };
        let is_own = self.is_mine(target);
        if is_own && self.cfg.pin != Pin::Never && !win::is_presenting() {
            win::unminimize(target);
            // Agents that work at the same time leave each other's windows where they are.
            if !win::is_on_top(target) || win::is_hidden(target) {
                let _turn = Turn::take(target); // or it comes between a drop and its target
                win::raise(target, self.cfg.pointer || self.cfg.pin == Pin::Always);
            }
        }
        win::mark(target, Some(self.slot.number));
        self.overlay.attach(target, is_own && self.cfg.pin == Pin::Working);
    }

    /// Lifts Claude's window when others cover it and no page came for a while: Firefox may tell of
    /// a new page only once the window can be seen.
    fn uncover(&mut self, since: Instant) {
        let covered = |h: HWND| self.is_mine(h) && win::is_hidden(h);
        if since.elapsed() > Duration::from_millis(400) && self.cfg.pin != Pin::Never && self.target.is_some_and(covered) {
            self.wake();
        }
    }

    fn hwnd(&self) -> Result<HWND> {
        let target = self.target.ok_or(NO_WINDOW)?;
        if win::is_open(target) { Ok(target) } else { Err(CLOSED.into()) }
    }

    fn switch_to(&mut self, hwnd: HWND) {
        if self.target != Some(hwnd) {
            self.let_go();
        }
        self.target = Some(hwnd);
        self.panel = None;
        self.toolbar = None;
        self.last.clear();
        self.last_page.clear();
        self.picture = None;
        self.leaving = None;
        self.known = win::windows_beside(hwnd);
        self.new_panels(hwnd, &mut String::new()); // those that are open already are no news
        self.wake();
    }

    /// Tells of what opened since Claude acted: a window, a download, a question of Firefox. Goes
    /// on looking for as long as `patience` when there is nothing yet.
    fn look_around(&mut self, patience: Duration, out: &mut String) {
        let end = Instant::now() + patience;
        let before = out.len();
        while let Ok(hwnd) = self.hwnd() {
            self.new_windows(hwnd, out);
            self.new_panels(hwnd, out);
            // One that came up by itself is the user's.
            let recent = self.acted.is_some_and(|(at, _)| at.elapsed() < Duration::from_secs(3));
            if let Some(dialog) = win::dialog_of(hwnd).filter(|_| recent) {
                out.push_str(&format!(
                    "the dialog {:?} of Windows came up and was closed again: upload gives a file to the page, fill with \"#ff8800\" a colour\n",
                    win::text_of(dialog)
                ));
                win::veil(dialog, true);
                win::dismiss(dialog);
                // Firefox comes to the front as it closes, and the caller hands that back.
                let _ = (0..25).any(|_| !win::is_open(dialog) || { sleep(20); false });
                sleep(120);
            }
            if out.len() > before || Instant::now() >= end || self.halted().is_err() {
                break;
            }
            sleep(40);
        }
    }

    fn new_windows(&mut self, hwnd: HWND, out: &mut String) {
        let new: Vec<HWND> = win::windows_beside(hwnd).into_iter().filter(|h| !self.known.contains(h)).collect();
        for window in new {
            // Another agent marks a window of its own before its turn ends.
            let Ok(turn) = Turn::take(window) else { continue };
            self.known.push(window);
            let taken = win::agent_in(window).is_some();
            let recent = self.acted.filter(|(at, _)| at.elapsed() < Duration::from_secs(3));
            let Some((_, input)) = recent.filter(|_| !taken) else { continue };
            // The user can open a window too, when they are in this Firefox.
            let users = win::users_window_beside(hwnd).is_some_and(|h| win::agent_in(h).is_none()) && win::last_press() != input;
            if !users {
                win::mark(window, Some(self.slot.number));
                self.guests.push(window);
            }
            drop(turn);
            // The title comes with the page.
            let end = Instant::now() + Duration::from_millis(700);
            while !win::text_of(window).contains(" — ") && win::is_open(window) && Instant::now() < end {
                sleep(25);
            }
            let title = cut(&win::text_of(window), 80);
            out.push_str(&if users {
                format!("a new window opened, by the page or by the user: {title:?}\n")
            } else {
                format!("a new window opened: {title:?}. [\"use\",\"new\"] works in it, [\"use\",\"own\"] comes back\n")
            });
        }
    }

    fn new_panels(&mut self, hwnd: HWND, out: &mut String) {
        let Ok(root) = self.uia.window(hwnd) else { return };
        for (id, panel) in self.uia.panels(&root) {
            // The newest download comes first, above those from before.
            let first = match id.as_str() {
                "downloadsPanel" => self.uia.of_kind(&panel, UIA_ListItemControlTypeId).into_iter().next(),
                "notification-popup" => self.uia.children(&panel).into_iter().next(),
                _ => continue,
            };
            let Some(first) = first.filter(|e| !self.told.contains(&page::identity(e))) else { continue };
            self.told.push(page::identity(&first));
            // The panel shows a moment before its texts do.
            let names = |of: &Element, kind| {
                let ask = || self.uia.of_kind(of, kind).iter().map(page::name_now).filter(|n| !n.trim().is_empty()).collect::<Vec<_>>();
                (0..20).map(|_| ask()).find(|n| !n.is_empty() || { sleep(25); false }).unwrap_or_default().join(", ")
            };
            out.push_str(&if id == "downloadsPanel" {
                format!("download: {}\n", names(&first, UIA_GroupControlTypeId))
            } else {
                let buttons = names(&panel, UIA_ButtonControlTypeId);
                let question = page::name_now(&first);
                format!("Firefox asks the user: {question:?} ({buttons}). It is theirs to answer: ask them, then click with {{\"browser\":true}}\n")
            });
        }
    }

    // ------------------------------------------------------------ reading

    /// The part of the window that shows the open tab: its page, and any dialog over it.
    fn panel(&mut self) -> Result<Element> {
        let hwnd = self.hwnd()?;
        if let Some(panel) = self.panel.as_ref().filter(|p| page::class_now(p).contains("deck-selected")) {
            return Ok(panel.clone());
        }
        let root = self.uia.window(hwnd).map_err(err)?;
        let panel = self
            .uia
            .by_id(&root, "tabbrowser-tabpanels")
            .and_then(|deck| self.uia.children(&deck).into_iter().find(|c| page::class_now(c).contains("deck-selected")))
            .or_else(|| self.uia.document(&root))
            .ok_or("the window shows no page yet")?;
        self.panel = Some(panel.clone());
        Ok(panel)
    }

    fn document(&mut self) -> Result<Element> {
        let panel = self.panel()?;
        self.uia.document(&panel).ok_or_else(|| "the tab shows no page yet".into())
    }

    fn url(&mut self) -> String {
        self.document().ok().and_then(|d| page::value_now(&d)).unwrap_or_default()
    }

    fn nodes(&mut self, fast: bool) -> Result<Vec<Node>> {
        let panel = self.panel()?;
        self.keep_hover();
        let mut nodes = self.uia.read(&panel, fast).map_err(err)?;
        // A window that is covered up reports everything as out of view: read it all then.
        if fast && nodes.len() <= 2 {
            nodes = self.uia.read(&panel, false).map_err(err)?;
        } else if let Some(surface) = page::surface(self.hwnd()?).filter(|_| fast && !(self.faded.shown.is_empty() && self.faded.dim.is_empty())) {
            let is = |id: &[i32], solid: bool| page::is_solid(&surface, id) == Some(solid);
            // A box that closed again stays in view for Firefox until something on the page moves.
            let closed: Vec<&Vec<i32>> = self.faded.dim.iter().filter(|id| is(id, false)).collect();
            drop_parts(&mut nodes, |n| n.role.is_none() && closed.contains(&&page::identity(&n.el)));
            for el in &self.faded.shown {
                if is(&page::identity(el), true) {
                    let before = nodes.len();
                    nodes.extend(self.uia.read(el, false).map_err(err)?);
                    nodes[before..].iter_mut().for_each(|n| n.block += before);
                }
            }
        }
        // The address that Firefox shows in the corner while the pointer is on a link.
        drop_parts(&mut nodes, |n| n.id_hint == "statuspanel-label");
        Ok(nodes)
    }

    /// Finds what shows on the page although Firefox calls it out of view. Returns whether that is
    /// something else than before.
    fn look_closer(&mut self) -> bool {
        let (Ok(hwnd), Ok(document)) = (self.hwnd(), self.document()) else { return false };
        let Some(surface) = page::surface(hwnd) else { return false };
        let page = page::identity(&document);
        if page != self.faded.page {
            self.faded = Faded { page, ..Default::default() };
        }
        let mut shown: Vec<Element> = Vec::new();
        for el in self.uia.unseen(&document).into_iter().take(60) {
            let id = page::identity(&el);
            let was_dim = self.faded.dim.contains(&id);
            match page::is_solid(&surface, &id) {
                Some(false) if !was_dim => self.faded.dim.push(id),
                Some(true) if (was_dim || page::is_tooltip(&el)) && !shown.iter().any(|s| self.uia.lies_in(&el, s)) => shown.push(el),
                _ => {}
            }
        }
        let ids = |all: &[Element]| all.iter().map(page::identity).collect::<Vec<_>>();
        let before = std::mem::replace(&mut self.faded.shown, shown);
        ids(&before) != ids(&self.faded.shown)
    }

    /// Whether a box around what is clicked is see-through now, out of all or of those that were so
    /// before.
    fn is_in_dim(&self, of_all: bool) -> bool {
        let surface = self.hwnd().ok().and_then(page::surface);
        let mut boxes = self.faded.around.iter().filter(|id| of_all || self.faded.dim.contains(id));
        surface.is_some_and(|s| boxes.any(|id| page::is_solid(&s, id) == Some(false)))
    }

    /// Waits for the end of a script that the page is stuck in since the last step that acted, for
    /// some seconds at most: it shows nothing new until then. Returns whether there was one.
    fn outlast(&mut self) -> bool {
        self.look_for_hang();
        let Some(hwnd) = self.target.filter(|_| !self.hangs.is_empty()) else { return false };
        let all = Toil::from_now(hwnd);
        let mut waited = false;
        while !self.hangs.is_empty() && all.since.elapsed() < Duration::from_secs(4) && self.halted().is_ok() {
            let toil = Toil::from_now(hwnd);
            sleep(150);
            // On a busy computer the script gets less of the processor at times.
            let (now, so_far) = (toil.busy(40), all.busy(60));
            self.hangs.retain(|page| now.contains(page) && so_far.contains(page));
            waited |= !self.hangs.is_empty();
        }
        if waited && self.hangs.is_empty() {
            win::wait_for_rest(hwnd, Duration::from_secs(1)); // what the script changed comes now
        }
        waited
    }

    /// Notes which pages may be stuck in a script: they worked for most of the time since the last
    /// step that acted, and not before it, as a game in a tab of the user does. A page that has only
    /// just come is no such case, and after half a minute the next step gets its try.
    fn look_for_hang(&mut self) {
        let toil = self.toil.as_ref().filter(|toil| self.young.is_none() && toil.since.elapsed() < Duration::from_secs(30));
        let Some(toil) = toil else { return self.hangs.clear() };
        if let Some(loud) = self.loud.as_ref().filter(|_| self.hangs.is_empty()) {
            self.hangs = toil.busy(50);
            self.hangs.retain(|page| !loud.contains(page));
        }
    }

    /// Waits a moment for what a click or a hover brings, which `lines` do not show yet. Firefox
    /// tells of a dialog that fades in or out only at the end.
    fn let_show(&mut self, lines: Vec<Vec<String>>) -> Result<Vec<Vec<String>>> {
        let end = Instant::now() + Duration::from_millis(450);
        while !self.look_closer() && !self.is_in_dim(false) && Instant::now() < end && self.halted().is_ok() {
            sleep(40);
            if self.lines()? != lines {
                return self.settle(Duration::from_millis(700));
            }
        }
        self.lines()
    }

    /// Why nothing of the last click may show in a reading of the page.
    fn why_same(&mut self) -> String {
        let nodes = self.faded.over.take().and_then(|el| self.uia.read(&el, false).ok()).unwrap_or_default();
        if let Some(n) = nodes.iter().find(|n| !n.name.is_empty()) {
            return format!(": what was clicked lies under {}", quoted(&cut(&n.name, 60)));
        }
        if self.is_in_dim(true) {
            return ", but the box around what was clicked turned see-through: it closed, or it is dimmed. shot shows it".into();
        }
        String::new()
    }

    /// The toolbars, tabs, menus and prompts of the browser itself, without any page.
    fn browser_nodes(&mut self) -> Result<Vec<Node>> {
        let root = self.uia.window(self.hwnd()?).map_err(err)?;
        let mut nodes = self.uia.read(&root, true).map_err(err)?;
        drop_parts(&mut nodes, |n| n.id_hint == "tabbrowser-tabpanels");
        for n in &mut nodes {
            n.visible = n.rect.right > n.rect.left && n.rect.bottom > n.rect.top;
        }
        Ok(nodes)
    }

    fn lines(&mut self) -> Result<Vec<Vec<String>>> {
        let scale = win::scale_of(self.hwnd()?);
        let nodes = self.nodes(true)?;
        Ok(page::render(&nodes, &mut self.refs, false, false, scale))
    }

    /// Reads until two readings agree, so that a page in motion is not reported half way.
    fn settle(&mut self, at_most: Duration) -> Result<Vec<Vec<String>>> {
        self.unsettled = false;
        self.dirty = false;
        let start = Instant::now();
        sleep(30);
        let mut before = self.lines()?;
        loop {
            sleep(65);
            let now = self.lines()?;
            let waits = now != before || start.elapsed() < Duration::from_millis(500) && self.lags();
            if !waits || start.elapsed() >= at_most {
                let now = if self.look_closer() { self.lines()? } else { now };
                self.rested = Some((Instant::now(), now.clone()));
                return Ok(now);
            }
            before = now;
        }
    }

    /// Whether the window has a new title that the page does not tell yet. Firefox tells of all that
    /// changed on a page in one go, and a busy one does so well after it changed the title.
    fn lags(&mut self) -> bool {
        let Ok(page) = self.document() else { return false };
        let title: String = page::squeeze(&page::name_now(&page)).chars().take(100).collect();
        self.hwnd().is_ok_and(|hwnd| !page::squeeze(&win::text_of(hwnd)).starts_with(&title))
    }

    /// Whether the open tab is still loading its page: Firefox then shows its stop button.
    fn loading(&mut self) -> bool {
        let Ok(hwnd) = self.hwnd() else { return false };
        if self.toolbar.as_ref().is_none_or(|t| page::rect_now(t).is_none()) {
            self.toolbar = self.uia.window(hwnd).ok().and_then(|root| self.uia.by_id(&root, "nav-bar"));
        }
        self.toolbar.as_ref().is_some_and(|bar| self.uia.by_id(bar, "stop-button").is_some())
    }

    /// The question that Firefox shows over the page, like an alert or a sign-in. The page waits for
    /// the answer.
    fn question(&mut self) -> Option<Element> {
        let panel = self.panel().ok()?;
        self.uia.children(&panel).into_iter().find(|c| page::class_now(c).contains("dialogFrame"))
    }

    fn is_asked(&mut self) -> bool {
        self.question().is_some()
    }

    /// Waits for a page on its way to finish loading, after the tab showed `old`. Returns false
    /// when it takes too long, or when the new page goes on loading but no longer changes.
    fn arrived(&mut self, old: &Visit, at_most: Duration) -> bool {
        const AT_REST: Duration = Duration::from_secs(4);
        let start = Instant::now();
        let mut rests: Option<(usize, Instant)> = None;
        let mut look = Duration::from_millis(300);
        while self.loading() {
            if start.elapsed() >= at_most || self.halted().is_err() {
                return false;
            }
            if start.elapsed() > look {
                look = start.elapsed() + Duration::from_millis(300);
                if self.is_asked() {
                    return true;
                }
                let now = self.visited();
                if !now.0.is_empty() && now != *old {
                    let size = self.document().ok().and_then(|d| page::text_now(&d, 2_000_000)).map_or(0, |t| t.len());
                    let since = rests.filter(|r| r.0 == size).map_or_else(Instant::now, |r| r.1);
                    if size > 0 && since.elapsed() > AT_REST {
                        return false;
                    }
                    rests = Some((size, since));
                }
            }
            if start.elapsed() > Duration::from_secs(1) {
                self.behind = None;
            }
            sleep(15);
        }
        true
    }

    /// Some sites show an empty page first, which checks the browser and then loads the real one.
    /// Waits a moment for that.
    fn pass_blank(&mut self, old: &Visit) {
        let end = Instant::now() + Duration::from_millis(2500);
        let has_none = |url: String| url.starts_with("http") || url == "about:blank";
        let is_blank =
            |s: &mut Session| has_none(s.url()) && s.page_text().is_some_and(|t| has_no_text(&t)) && s.lines().is_ok_and(|l| l.is_empty());
        while (is_blank(self) || self.pdf_opens()) && Instant::now() < end && !self.is_asked() && self.halted().is_ok() {
            sleep(40);
            if self.loading() {
                self.arrived(old, Duration::from_secs(12));
            }
        }
    }

    /// Whether the tab shows a PDF whose text does not stand there yet.
    fn pdf_opens(&mut self) -> bool {
        let is_pdf = self.document().is_ok_and(|d| self.uia.shows_pdf(&d));
        is_pdf && self.nodes(true).is_ok_and(|nodes| !nodes.iter().any(|n| n.class.starts_with("textLayer")))
    }

    /// The text of the page, to tell whether a click changed anything.
    fn page_text(&mut self) -> Option<String> {
        self.document().ok().and_then(|d| page::text_now(&d, 200_000))
    }

    fn visited(&mut self) -> Visit {
        let Ok(document) = self.document() else { return Default::default() };
        (page::value_now(&document).unwrap_or_default(), page::identity(&document))
    }

    /// After a new address: waits for the page to arrive, then to hold still. Returns false when
    /// the tab stayed where it was.
    fn loaded(&mut self, old: &Visit, wanted: &str) -> bool {
        let start = Instant::now();
        let mut rested = false;
        let moved = loop {
            sleep(20);
            let now = self.visited();
            let waited = start.elapsed();
            let is_late = waited > Duration::from_millis(700) && !self.loading();
            // Pages of Firefox itself, like about:config, never tell their address.
            let blank = now.0.is_empty() && (!is_late || now.1.is_empty());
            // Firefox takes the address from the tab, so the page from before can tell the new one.
            let lingers = !wanted.is_empty() && now.1 == old.1 && bare(&now.0) != bare(&old.0) && waited < Duration::from_secs(1);
            if !blank && !lingers && now != *old && (now.0 != "about:blank" || wanted.starts_with("about:")) {
                break true;
            }
            // Firefox sometimes tells of a page only after a second, or not at all until it is
            // opened again. The latter are mostly pages of its own.
            let stays = now == *old && !old.1.is_empty() || now.0 == "about:blank";
            let patience = Duration::from_millis(if wanted.starts_with("about:") { 1200 } else { 3000 });
            let mut nowhere = is_late && (stays || waited > patience);
            // On a busy computer even a quick page takes longer to show.
            if let Some(hwnd) = self.target.filter(|_| nowhere && !std::mem::replace(&mut rested, true)) {
                win::wait_for_rest(hwnd, Duration::from_millis(1500));
                nowhere = false;
            }
            if waited > Duration::from_secs(12) || nowhere || self.halted().is_err() || self.hwnd().is_err() {
                break false;
            }
            if waited > Duration::from_millis(300) && self.is_asked() {
                break true;
            }
            if waited > Duration::from_secs(1) {
                self.behind = None; // a slow page, and the user may want to click here
            }
            if now.1.is_empty() && waited > Duration::from_millis(300) {
                self.behind.iter().for_each(Behind::enable);
                self.uncover(start);
            }
        };
        self.arrived(old, Duration::from_secs(20));
        if !wanted.starts_with("about:") {
            self.pass_blank(old);
        }
        let _ = self.settle(Duration::from_millis(1500));
        if moved {
            self.last.clear();
            self.young = Some(Instant::now());
        }
        moved
    }

    /// Notes the page before something that can lead away from it: a click, a key, a choice.
    /// `leads_to` is the address of a link.
    fn leave(&mut self, leads_to: Option<String>) -> Leaving {
        let page = self.visited();
        let expects = leads_to.is_some_and(|to| to.starts_with("http") && to != page.0);
        self.acted = Some((Instant::now(), win::last_press()));
        self.rested = None;
        self.filled.clear();
        self.before = if expects { self.page_text() } else { None };
        Leaving { loading: self.loading(), page, tab: self.panel.clone(), expects, at: Instant::now() }
    }

    /// Notes that it is done.
    fn left(&mut self, from: Leaving) {
        self.leaving = Some(Leaving { at: Instant::now(), ..from });
    }

    /// Waits for the page that the last step led to, if it did, so that nothing works on the one
    /// that goes away. Returns whether the page is whole.
    fn follow(&mut self) -> bool {
        let Some(from) = self.leaving.take() else { return !self.loading() };
        // Firefox starts to load within a few milliseconds. A page that swaps its content by
        // itself fetches that first, and one that was loading already does not show the start.
        let patience = Duration::from_millis(if from.expects || from.loading { 1000 } else { 60 });
        while (from.loading || !self.loading()) && self.visited() == from.page {
            if from.at.elapsed() >= patience || self.halted().is_err() || self.hwnd().is_err() {
                self.stayed = from.expects;
                return !self.loading();
            }
            sleep(4);
        }
        self.overlay.unlight();
        self.dirty = true;
        // Between two pages there is a moment without any, a longer one when Firefox is busy.
        loop {
            let now = self.visited();
            let patience = Duration::from_millis(if now.1.is_empty() { 3000 } else { 700 });
            if !now.0.is_empty() || from.at.elapsed() >= patience || self.is_asked() || self.halted().is_err() || self.hwnd().is_err() {
                break;
            }
            self.uncover(from.at);
            sleep(10);
        }
        let whole = self.arrived(&from.page, Duration::from_secs(12));
        // A new page can show a moment after it has loaded. For a download none does.
        let end = Instant::now() + Duration::from_millis(if from.expects { 700 } else { 150 });
        let mut moved = self.visited() != from.page;
        while !moved && Instant::now() < end && !self.is_asked() && self.hwnd().is_ok() {
            sleep(10);
            moved = self.visited() != from.page;
        }
        self.stayed = from.expects && !moved;
        if moved {
            self.last.clear(); // the report tells of the new page as a whole
            // The tab from before is still there, behind this one.
            let is_other = |now: Element, then: &Element| page::identity(&now) != page::identity(then) && !page::class_now(then).is_empty();
            self.in_new_tab |= from.tab.as_ref().is_some_and(|then| self.panel().is_ok_and(|now| is_other(now, then)));
            self.pass_blank(&from.page);
            self.swap(&from.page);
            self.young = Some(Instant::now());
        }
        whole
    }

    /// Some sites change the address first and fetch the content after that, on the same page:
    /// waits until something else stands there.
    fn swap(&mut self, old: &Visit) {
        let (now, before) = (self.visited(), self.before.clone());
        if now.1 != old.1 || bare(&now.0) == bare(&old.0) {
            return;
        }
        let start = Instant::now();
        self.swapped = Some(start);
        let Some(before) = before else {
            // It can also be the page from before, which goes away in a moment.
            let _ = (0..20).any(|_| self.visited().1 != old.1 || { sleep(10); false });
            return;
        };
        // A detail can also change on the old content, as when a number comes late.
        let (mut last, mut since) = (before.clone(), start);
        while start.elapsed() < Duration::from_secs(4) && self.halted().is_ok() {
            let Some(text) = self.page_text() else { return };
            if text != last {
                (last, since) = (text, Instant::now());
            }
            if is_other_text(&before, &last) || last != before && since.elapsed() > Duration::from_millis(700) {
                return;
            }
            sleep(40);
        }
    }

    fn tell_of_tab(&mut self, out: &mut String) {
        if std::mem::take(&mut self.in_new_tab) {
            out.push_str("(that opened a new tab, which is in use now: close comes back to the one before)\n");
        }
    }

    fn page_line(&mut self) -> String {
        let title = self.document().map(|d| page::squeeze(&page::name_now(&d))).unwrap_or_default();
        format!("page: {} — {}", cut(&title, 80), cut(&self.url(), 300))
    }

    /// Says what the last steps changed, in as few lines as it takes. Returns whether they did.
    fn report(&mut self, out: &mut String) -> Result<bool> {
        let may_open = self.unsettled || self.hovering;
        let (whole, mut lines) = match self.rested.take().filter(|(at, _)| at.elapsed() < Duration::from_millis(20)) {
            // The last step has just waited for the page.
            Some((_, lines)) => (!self.loading(), lines),
            None => (self.follow(), self.settle(Duration::from_millis(1300))?),
        };
        // A page that shows something new since the last report is not stuck.
        let answers = !self.last.is_empty() && lines != self.last;
        if answers {
            self.hangs.clear();
        }
        if self.refill(out) || !answers && self.outlast() {
            lines = self.settle(Duration::from_millis(700))?;
        }
        // A new page can have its text a moment before any of it counts as in view.
        let end = Instant::now() + Duration::from_millis(1500);
        while lines.is_empty() && Instant::now() < end && self.page_text().is_some_and(|t| !has_no_text(&t)) {
            lines = self.settle(Duration::from_millis(300))?;
        }
        if self.is_asked() {
            out.push_str("(Firefox asks something over the page: answer that first)\n");
        } else if !whole || self.pdf_opens() {
            out.push_str("(the page is still loading: wait for a text of it, or see again)\n");
        }
        self.tell_of_tab(out);
        let page = self.page_line();
        let moved = page != self.last_page;
        let (mut new, mut changed, mut gone) = page::changes(&self.last, &lines);
        // On a page that has only just come nothing was clicked yet.
        let in_box = self.faded.around.iter().any(|id| self.faded.dim.contains(id));
        let may_fade = (moved || new.is_empty() || in_box) && !self.faded.dim.is_empty();
        let nothing = !moved && new.is_empty() && changed.is_empty() && gone.is_empty();
        if !self.hangs.is_empty() {
            out.push_str(&format!("({HANGS})\n"));
        } else if may_open && self.young.is_none() && (may_fade || nothing) {
            lines = self.let_show(lines)?;
            (new, changed, gone) = page::changes(&self.last, &lines);
        }
        let same = new.is_empty() && changed.is_empty() && gone.is_empty();
        let shown = gone.len().min(12);
        let mut told = String::from("changed on the page:\n");
        let none: &[Vec<String>] = &[];
        for (pieces, mark, whole) in [(&changed[..], "~ ", none), (&new[..], "+ ", &lines[..]), (&gone[..shown], "- ", none)] {
            page::rows(pieces, whole).iter().for_each(|row| told.push_str(&format!("{mark}{}\n", cut(row, 700))));
        }
        if gone.len() > shown {
            told.push_str(&format!("- ({} more)\n", gone.len() - shown));
        }
        let mut view = format!("{page}\n");
        push_lines(&mut view, &page::joined(&lines), 160);
        if lines.is_empty() {
            view.push_str(&format!("({EMPTY})\n"));
        }
        // Many changes come as the whole view, when that is the shorter of the two.
        let many = new.len() + changed.len() > 60 && told.len() >= view.len();
        if moved || self.last.is_empty() || many {
            out.push_str(&view);
        } else if same {
            if self.hangs.is_empty() {
                out.push_str(&format!("(nothing changed on the page{})\n", self.why_same()));
            }
        } else {
            out.push_str(&told);
        }
        self.last = lines;
        self.last_page = page;
        Ok(moved || !same)
    }

    /// Firefox reports a change a moment after it happened. A reading asked for right after
    /// an action, or of what a hover keeps open, waits for the page to hold still, or it would
    /// show the page as it was.
    fn fresh(&mut self, out: &mut String) {
        if self.dirty || self.hovering {
            let _ = self.settle(Duration::from_millis(900));
            if self.refill(out) {
                let _ = self.settle(Duration::from_millis(900));
            }
        }
        if self.outlast() {
            let _ = self.settle(Duration::from_millis(900));
        }
        if !self.hangs.is_empty() {
            out.push_str(&format!("({HANGS})\n"));
        }
    }

    fn see(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let everything = step.flag("all");
        if !everything && !self.dirty {
            self.look_closer();
        }
        self.fresh(out);
        let scale = win::scale_of(self.hwnd()?);
        let lines = if step.flag("browser") {
            let nodes = self.browser_nodes()?;
            page::render(&nodes, &mut self.refs, false, false, scale)
        } else {
            let nodes = self.nodes(!everything)?;
            let lines = page::render(&nodes, &mut self.refs, everything, false, scale);
            if !everything {
                self.last = lines.clone();
                self.last_page = self.page_line();
            }
            lines
        };
        let lines = page::joined(&lines);
        let most = step.opt_num("max").map_or(250, |n| n as usize);
        match step.maybe(0) {
            Some(pattern) => {
                let re = regex(&pattern)?;
                let kept: Vec<String> = lines.into_iter().filter(|l| re.is_match(l)).collect();
                if kept.is_empty() {
                    out.push_str(&format!("no line matches {pattern:?}\n"));
                }
                push_lines(out, &kept, most);
            }
            None => {
                if !step.flag("browser") {
                    out.push_str(&self.page_line());
                    out.push('\n');
                }
                if lines.is_empty() {
                    out.push_str(&format!("({EMPTY})\n"));
                }
                push_lines(out, &lines, most);
            }
        }
        Ok(Did::Saw)
    }

    /// The text of the whole page, without the numbers: for reading, not for acting.
    fn read(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let re = step.maybe(0).map(|p| regex(&p)).transpose()?;
        let is_wanted = |l: &String| re.as_ref().is_none_or(|re| re.is_match(l));
        let acted = self.dirty;
        self.fresh(out);
        let scale = win::scale_of(self.hwnd()?);
        let text = |s: &mut Session| s.nodes(false).map(|nodes| page::joined(&page::render(&nodes, &mut s.refs, true, true, scale)));
        let mut lines = text(self)?;
        if acted && !lines.iter().any(is_wanted) {
            sleep(400); // what a step brings up can come late
            lines = text(self)?;
        }
        let most = step.opt_num("max").map_or(12_000, |n| n as usize);
        let (mut used, mut left) = (0, 0);
        for line in lines.iter().filter(|l| is_wanted(l)) {
            let size = line.chars().count() + 1;
            if used + size > most {
                left += size;
                continue;
            }
            used += size;
            out.push_str(line);
            out.push('\n');
        }
        if used == 0 && left == 0 {
            out.push_str("(no text)\n");
        }
        if left > 0 {
            out.push_str(&format!("({left} more characters: pass a pattern, or {{\"max\":n}})\n"));
        }
        Ok(Did::Read)
    }

    /// Looks for a pattern on the whole page. The page's text comes in one quick call; names
    /// that only assistive tools see, like the label of an icon, need the slower reading.
    fn find_text(&mut self, re: &Regex) -> Result<Option<String>> {
        if let Some(text) = self.document().ok().and_then(|d| page::text_now(&d, 2_000_000)) {
            if let Some(m) = re.find(&text) {
                let (mut from, mut to) = (m.start().saturating_sub(40), (m.end() + 60).min(text.len()));
                while !text.is_char_boundary(from) {
                    from -= 1;
                }
                while !text.is_char_boundary(to) {
                    to += 1;
                }
                return Ok(Some(page::squeeze(&text[from..to].replace('\u{fffc}', " "))));
            }
        }
        Ok(self.nodes(false)?.into_iter().find(|n| !n.name.is_empty() && n.kind != 50030 && re.is_match(&n.name)).map(|n| n.name))
    }

    fn wait(&mut self, step: &Step, out: &mut String, gone: bool) -> Result<Did> {
        let pattern = step.text(0, "a pattern")?;
        let re = regex(&pattern)?;
        let seconds = step.number(1).unwrap_or(15.0).clamp(0.0, 300.0);
        let end = Instant::now() + Duration::from_secs_f64(seconds);
        self.overlay.say("waiting");
        loop {
            let hit = self.find_text(&re).unwrap_or(None);
            if hit.is_some() != gone {
                out.push_str(&match hit {
                    Some(line) => format!("there: {}\n", cut(&line, 200)),
                    None => format!("gone: {pattern}\n"),
                });
                return Ok(Did::Acted);
            }
            if Instant::now() >= end {
                return Err(format!("{pattern:?} is {} on the page after {seconds} s", if gone { "still" } else { "not" }));
            }
            self.halted()?;
            self.hwnd()?;
            sleep(80);
        }
    }

    /// Where the links of the page lead, so that one can be opened without a click.
    fn links(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        self.fresh(out);
        let re = step.maybe(0).map(|p| regex(&p)).transpose()?;
        let most = step.opt_num("max").map_or(100, |n| n as usize);
        let nodes = self.nodes(false)?;
        let mut seen: HashSet<(String, &str)> = HashSet::new();
        // An address is told once, with the names of up to four links that lead there.
        let mut found: Vec<(Vec<String>, &str)> = Vec::new();
        let mut places: HashMap<&str, usize> = HashMap::new();
        for n in nodes.iter().filter(|n| n.role == Some("link")) {
            let (name, to) = (cut(&n.name, 120), n.value.as_deref().unwrap_or("?"));
            let wanted = re.as_ref().is_none_or(|re| re.is_match(&format!("{name} | {to}")));
            if !wanted || !seen.insert((name.clone(), to)) || seen.len() > most {
                continue;
            }
            match places.get(to).map(|at| &mut found[*at].0).filter(|names| names.len() < 4) {
                Some(names) => names.push(name),
                None => {
                    places.insert(to, found.len());
                    found.push((vec![name], to));
                }
            }
        }
        if found.is_empty() {
            out.push_str("(no such link)\n");
        }
        for (names, to) in found {
            let names: Vec<&str> = names.iter().map(String::as_str).filter(|n| !n.is_empty()).collect();
            out.push_str(&cut(&format!("{} | {to}", names.join(" / ")), 700));
            out.push('\n');
        }
        if seen.len() > most {
            out.push_str(&format!("({} more links: links with a pattern narrows it down)\n", seen.len() - most));
        }
        Ok(Did::Read)
    }

    // ------------------------------------------------------------ finding

    fn resolve(&mut self, text: &str, step: &Step, out: &mut String) -> Result<Hit> {
        self.resolve_as(text, &[], step, out)
    }

    /// Finds what a text points at. `rather` names the roles to prefer, the best first, when the
    /// text gives none. What lies behind a question of the page is out of reach.
    fn resolve_as(&mut self, text: &str, rather: &[&str], step: &Step, out: &mut String) -> Result<Hit> {
        let hit = self.seek(text, rather, step, out)?;
        let Some(dialog) = self.question().filter(|_| USES_THE_PAGE.contains(&step.op.as_str()) && !step.flag("browser")) else { return Ok(hit) };
        if self.uia.lies_in(&hit.el, &dialog) {
            return Ok(hit);
        }
        Err(first_answer(&self.uia.read(&dialog, false).map_err(err)?))
    }

    fn seek(&mut self, text: &str, rather: &[&str], step: &Step, out: &mut String) -> Result<Hit> {
        let (role, name) = match Target::parse(text) {
            Target::Number(n) => {
                let (el, role, name, _) = self.refs.known.get(&n).cloned().ok_or(format!("no [{n}] in what was read: see again"))?;
                if page::rect_now(&el).is_none() {
                    return Err(format!("[{n}] {role} {name:?} is no longer on the page: see again"));
                }
                return Ok(Hit { el, role, name });
            }
            Target::Named { role, name } => (role, name),
        };
        if role.is_none() && name.is_empty() {
            return Err(format!("{} needs the name or the number of something, not an empty text", step.op));
        }
        // Search boxes come as either, and some change from one to the other as the page loads.
        let twin = role.as_deref().and_then(|r| [("combo", "input"), ("input", "combo")].into_iter().find(|t| t.0 == r)).map(|t| t.1);
        let near = step.opt_str("near").filter(|n| !n.trim().is_empty());
        let browser = step.flag("browser");
        let patience = step.opt_num("wait").map(|s| Duration::from_secs_f64(s.clamp(0.0, 120.0)));
        let end = Instant::now() + patience.unwrap_or(Duration::from_secs(4));
        let bare = page::role_in(&name).filter(|_| role.is_none());
        let aims = matches!(step.op.as_str(), "click" | "hover") && role.is_none();
        let mut mention: Option<String> = None;
        // A page that holds still will not grow the missing element: no use waiting it out.
        let mut still: Option<(u64, Instant)> = None;
        loop {
            // What is in view first: it is the quick reading, and usually what is meant. What lies
            // near a text can be out of view, while the text and a like match are not.
            for fast in [true, false] {
                if fast && near.is_some() {
                    continue;
                }
                self.halted()?;
                let nodes = if browser { self.browser_nodes()? } else { self.nodes(fast)? };
                let rather = if role.is_none() { rather } else { &[] };
                let better = rather.iter().find_map(|r| page::find(&nodes, Some(r), &name, near));
                // The label of a field can be in view while the field is not.
                let whole = !fast || browser;
                // The very name can be out of view while one that only resembles it is not.
                let is_exact = |n: &Node| name.is_empty() || n.name.to_lowercase() == name.to_lowercase();
                let found = match better {
                    None if !whole && !rather.is_empty() => None,
                    better => better
                        .or_else(|| page::find(&nodes, role.as_deref(), &name, near))
                        // "slider" means the slider, unless something is called that.
                        .filter(|(n, _)| bare.is_none() || is_exact(n) || rather.is_empty() && n.role.is_some())
                        .or_else(|| page::find(&nodes, Some(bare.filter(|_| whole)?), "", near))
                        .or_else(|| page::find(&nodes, Some(twin.filter(|_| whole)?), &name, near)),
                };
                if let Some((n, _)) = found.filter(|(n, _)| aims && page::only_mentions(n, &name)) {
                    mention = Some(cut(&n.name, 80));
                }
                if let Some((n, count)) = found.filter(|(n, _)| (whole || is_exact(n)) && !(aims && page::only_mentions(n, &name))) {
                    if count > 1 {
                        out.push_str(&format!("({count} match {text:?}: took the first. Use near, or a number from see)\n"));
                    }
                    if !n.enabled {
                        return Err(format!("{} {:?} is disabled", n.role.unwrap_or("text"), cut(&n.name, 60)));
                    }
                    if n.role.is_some() {
                        self.refs.number(n);
                    }
                    return Ok(Hit { el: n.el.clone(), role: n.role.unwrap_or("text"), name: n.name.clone() });
                }
                if !whole {
                    continue;
                }
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                for n in &nodes {
                    std::hash::Hash::hash(&(n.kind, &n.name), &mut hasher);
                }
                let print = std::hash::Hasher::finish(&hasher);
                let since = match still {
                    Some((p, since)) if p == print => since,
                    _ => Instant::now(),
                };
                still = Some((print, since));
                let fetches = self.swapped.is_some_and(|at| at.elapsed() < Duration::from_secs(5));
                let quiet = patience.is_none() && since.elapsed() > Duration::from_millis(if fetches { 2500 } else { 900 }) && !self.loading();
                if Instant::now() >= end || quiet {
                    let close = page::similar(&nodes, role.as_deref(), &name);
                    let hint = if close.is_empty() { String::new() } else { format!(". On the page: {}", close.join(", ")) };
                    let by = near.map(|n| format!(" near {n:?}")).unwrap_or_default();
                    let aside = mention.map(|m| format!(". Only a text mentions it, which \"text:{name}\" picks: {}", quoted(&m)));
                    return Err(format!("not on the page: {text:?}{by}{hint}{}", aside.unwrap_or_default()));
                }
            }
            self.held = None; // it may be on what a hover opens: that is opened again then
            sleep(110);
        }
    }

    fn in_view(&mut self, r: &RECT) -> bool {
        let view = self.panel().ok().and_then(|p| page::rect_now(&p));
        r.right > r.left && r.bottom > r.top && view.is_some_and(|v| inside(&v, centre(r).0, centre(r).1))
    }

    /// Scrolls an element into view when needed. Returns where it is on the screen.
    fn bring_into_view(&mut self, el: &Element) -> Option<RECT> {
        let view = page::rect_now(&self.panel().ok()?)?;
        let seen = |r: &RECT| r.right > r.left && r.bottom > r.top && inside(&view, centre(r).0, centre(r).1);
        let rests = |from: RECT| -> Option<RECT> {
            let mut last = from;
            for _ in 0..14 {
                sleep(45);
                let now = page::rect_now(el)?;
                if page::same_rect(&now, &last) {
                    break;
                }
                last = now;
            }
            Some(last)
        };
        let mut r = page::rect_now(el)?;
        if seen(&r) {
            return Some(r);
        }
        if let Some(scroll) = page::pattern::<IUIAutomationScrollItemPattern>(el, UIA_ScrollItemPatternId) {
            if unsafe { scroll.ScrollIntoView() }.is_ok() {
                r = rests(r)?;
            }
        }
        // Plain text cannot be asked to come into view: turn the wheel towards it.
        let hwnd = self.hwnd().ok()?;
        let (x, y) = centre(&view);
        let notch = 100.0 * win::scale_of(hwnd);
        for _ in 0..30 {
            if seen(&r) {
                break;
            }
            let notches = (((centre(&r).1 - y) as f32 / notch).round() as i32).clamp(-12, 12);
            let _turn = Turn::take(hwnd);
            let _lift = win::uncover(hwnd, x, y);
            if notches == 0 || win::wheel(hwnd, x, y, notches, false).is_err() {
                break;
            }
            let now = rests(r)?;
            if page::same_rect(&now, &r) {
                break;
            }
            r = now;
        }
        seen(&r).then_some(r)
    }

    fn ready(&self) -> Result<HWND> {
        let hwnd = self.hwnd()?;
        if win::is_minimized(hwnd) {
            win::unminimize(hwnd);
            sleep(200);
        }
        Ok(hwnd)
    }

    /// Moves Claude's pointer to a point of the screen.
    fn pointer(&mut self, hwnd: HWND, x: i32, y: i32) -> Result<()> {
        // What is aimed at may show only for a pointer that comes from where this one was.
        let from = self.rests.replace((x, y)).unwrap_or((x, y));
        let closed = std::mem::take(&mut self.hovering) && self.held.is_none();
        if self.lost_mouse(hwnd) || closed || !self.entered {
            self.enter(hwnd, from)?;
        }
        if closed {
            sleep(30); // what it opens takes a moment to show
        }
        win::move_to(hwnd, x, y, None)
    }

    fn enter(&mut self, hwnd: HWND, (x, y): (i32, i32)) -> Result<()> {
        // Firefox brings a window to the front that is pressed on before it has the focus. A hover
        // keeps its turn for longer, and the user may type in this Firefox meanwhile.
        let had_focus = self.focus.is_with(hwnd);
        let turn = self.focus.take(hwnd)?;
        // The lower edge of the bars above the page, where no button or field lies.
        let page = self.panel().ok().and_then(|p| page::rect_now(&p));
        let bar = page.filter(|p| p.top > win::window_rect(hwnd).top + 20).map(|p| (centre(&p).0, p.top - 3));
        win::enter(hwnd, x, y + 1, bar);
        if !had_focus {
            self.focus.give_back();
        }
        drop(turn);
        self.entered = true;
        win::move_to(hwnd, x, y, None)
    }

    /// Whether the user's mouse is or was in a window of this Firefox, which follows it then.
    fn lost_mouse(&mut self, hwnd: HWND) -> bool {
        let over = win::has_cursor(hwnd);
        let came_or_went = std::mem::replace(&mut self.under_cursor, over) != over;
        self.signals.real_mouse.swap(false, Ordering::Relaxed) || came_or_went || win::cursor_beside(hwnd)
    }

    /// Firefox has one mouse for all its windows, so the user's mouse or another agent can end a
    /// hover. This takes it back and keeps the other agents still, with a gap for them now and
    /// then.
    fn keep_hover(&mut self) {
        const AT_A_TIME: Duration = Duration::from_millis(1200);
        let Some(at) = self.rests.filter(|_| self.hovering) else { return };
        let Ok(hwnd) = self.hwnd() else { return };
        if self.held.as_ref().is_none_or(|h| h.since.elapsed() > AT_A_TIME) {
            if self.held.take().is_some() {
                sleep(5);
            }
            let Ok(held) = Held::new(hwnd) else { return };
            self.held = Some(held);
        } else if !self.lost_mouse(hwnd) {
            return;
        }
        let _ = self.enter(hwnd, at);
        sleep(30); // what it opens takes a moment to show
        self.under_cursor = win::has_cursor(hwnd);
    }

    /// A point where a click reaches an element, or else what lies over all of it.
    fn aim(&mut self, hwnd: HWND, el: &Element, r: &RECT) -> std::result::Result<(i32, i32), String> {
        // The middle, then other places, in percent. A link over two lines often has nothing in
        // the middle, and of a half covered thing one end is free.
        const SPOTS: [(i32, i32); 13] = [
            (50, 50), (50, 25), (50, 75), (10, 75), (90, 25), (25, 75), (75, 25), (10, 25), (90, 75), (25, 50), (75, 50), (50, 8), (50, 92),
        ];
        let Some(surface) = page::surface(hwnd) else { return Ok(centre(r)) };
        // Firefox does not find those at a point either.
        if self.faded.shown.iter().any(|shown| self.uia.lies_in(el, shown)) {
            return Ok(centre(r));
        }
        let view = self.panel().ok().and_then(|p| page::rect_now(&p));
        let mut over = String::new();
        // Firefox still reports a thing for a moment after it went away.
        for again in 0..3 {
            if again > 0 {
                sleep(70);
            }
            let mut other = None;
            for &(x, y) in &SPOTS[..if again == 0 { SPOTS.len() } else { 3 }] {
                let at = (r.left + (r.right - r.left) * x / 100, r.top + (r.bottom - r.top) * y / 100);
                if view.is_some_and(|v| !inside(&v, at.0, at.1)) {
                    continue;
                }
                match self.uia.top_at(&surface, at).map(|top| self.uia.meets(el, &top)) {
                    Some(Meets::It) => return Ok(at),
                    Some(Meets::Other(name)) => other = other.or(Some(name)),
                    Some(Meets::Nothing) | None => {}
                }
            }
            let Some(name) = other else { return Ok(centre(r)) };
            over = name;
        }
        Err(over)
    }

    /// Clicks an element. Returns what lies over it when that would get the click: then nothing
    /// is clicked.
    fn press(&mut self, hwnd: HWND, el: &Element, how: &Press) -> Result<Option<String>> {
        // What a hover opened can have closed again. The pointer opens it anew.
        if let Some(opener) = self.rests.filter(|_| self.hovering) {
            for _ in 0..3 {
                if !page::is_gone(el) {
                    break;
                }
                self.enter(hwnd, opener)?;
                sleep(40);
            }
        }
        let there = page::rect_now(el).filter(|r| !self.hovering || r.right > r.left);
        let r = there.ok_or(format!("{} {GONE}", how.detail))?;
        self.faded.around = self.uia.line_up(el).iter().skip(1).take(25).map(page::identity).collect();
        // A box that is just fading in takes the click only once it is there.
        if (0..16).all(|_| self.is_in_dim(false) && { sleep(40); true }) {
            return Ok(Some("a see-through box around it".into()));
        }
        let surface = page::surface(hwnd);
        self.faded.around.retain(|id| surface.as_ref().and_then(|s| page::is_solid(s, id)) == Some(true));
        let aimed = self.aim(hwnd, el, &r);
        let covers = |shown: &&Element| page::rect_now(shown).is_some_and(|b| inside(&b, centre(&r).0, centre(&r).1)) && !page::is_tooltip(shown);
        self.faded.over = self.faded.shown.iter().find(covers).filter(|shown| !self.uia.lies_in(el, shown)).cloned();
        match aimed {
            Ok(at) => self.press_at(hwnd, el, at, r, how).map(|_| None),
            Err(_) if self.hovering && page::is_gone(el) => self.press_at(hwnd, el, centre(&r), r, how).map(|_| None),
            Err(over) => Ok(Some(over)),
        }
    }

    /// Glides to a point of an element, which was at `r` then, and clicks there.
    fn press_at(&mut self, hwnd: HWND, el: &Element, (mut x, mut y): (i32, i32), mut r: RECT, how: &Press) -> Result<()> {
        let opener = self.rests.filter(|_| self.hovering);
        let name = page::squeeze(&page::name_now(el));
        let on_page = self.in_view(&r); // the address bar is not
        for _ in 0..3 {
            self.overlay.reach((x, y), how.doing, how.detail, Some(r));
            let now = page::rect_now(el).filter(|now| opener.is_none() && now.right > now.left);
            // It can move while the pointer is on its way.
            let Some(now) = now.filter(|now| !page::same_rect(now, &r)) else { break };
            (x, y, r) = (x + now.left - r.left, y + now.top - r.top, now);
        }
        self.halted()?;
        let _turn = self.focus.take(hwnd)?;
        self.pointer(hwnd, x, y)?;
        sleep(10);
        if let Some(opener) = opener {
            for _ in 0..3 {
                if page::rect_now(el).is_some_and(|now| page::same_rect(&now, &r)) {
                    break;
                }
                self.enter(hwnd, opener)?;
                sleep(40);
                win::move_to(hwnd, x, y, None)?;
                sleep(10);
            }
        }
        // Some pages put an equal thing in the same place again and again.
        let has_twin = |s: &Session| page::surface(hwnd).and_then(|at| s.uia.top_at(&at, (x, y))).is_some_and(|top| s.uia.bears(&top, &name));
        let left_view = on_page && !self.in_view(&RECT { left: x - 1, top: y - 1, right: x + 1, bottom: y + 1 });
        if opener.is_none() && (left_view || page::is_gone(el) && !has_twin(self)) {
            self.overlay.unlight();
            return Err(format!("{} {GONE}", how.detail));
        }
        let (x, y) = if opener.is_none() { moved_along((x, y), el, &r) } else { (x, y) };
        self.overlay.click();
        if opener.is_some() && how.count == 1 && how.mods.is_empty() {
            win::click_hovered(hwnd, x, y, how.button)?;
        } else {
            win::click(hwnd, x, y, how.button, how.count, how.mods)?;
        }
        // A page to type into in a frame misses the focus when the click overtakes the news that
        // the window has it.
        if page::is_page(el) {
            let _ = page::take_focus(el);
        }
        Ok(())
    }

    /// Takes the turn for keys. Firefox does not move its focus into a window that is kept
    /// behind: keys would go to the page that had it last, and that can be the user's own. So the
    /// page here is given it by itself, unless a field of Firefox, like the address bar, has it.
    fn take_keys(&mut self, hwnd: HWND) -> Result<Turn> {
        let turn = self.focus.take(hwnd)?;
        if !win::is_behind(hwnd) {
            return Ok(turn);
        }
        let (root, panel) = (self.uia.window(hwnd).map_err(err)?, self.panel()?);
        let frame = self.uia.frame(&panel).ok_or("the tab shows no page yet")?;
        if !self.uia.bar_has_focus(&root, &panel, &frame) {
            page::take_focus(&frame).map_err(err)?;
        }
        Ok(turn)
    }

    /// Types a text where the focus is, and takes the focus back whenever the user takes it along to
    /// another window of this Firefox.
    fn type_all(&mut self, hwnd: HWND, mut turn: Turn, text: &str, line_break: LineBreak) -> Result<Turn> {
        let text = text.replace("\r\n", "\n");
        let mut rest = win::type_text(hwnd, &text, line_break)?;
        while !rest.is_empty() {
            drop(turn);
            sleep(40); // Firefox hears a moment later that the user came
            self.halted()?;
            turn = self.take_keys(hwnd)?;
            rest = win::type_text(hwnd, rest, line_break)?;
        }
        Ok(turn)
    }

    fn strike(&mut self, hwnd: HWND, keys: &str) -> Result<()> {
        let _turn = self.take_keys(hwnd)?;
        win::send_chord(hwnd, &Chord::parse(keys)?)
    }

    /// Typing goes to whatever has the focus. After a click, that may still be on its way: a
    /// dialog opening, a field appearing. Wait for the page to hold still first.
    fn focus_ready(&mut self) {
        if self.unsettled {
            let _ = self.settle(Duration::from_millis(700));
        }
    }

    // ------------------------------------------------------------ asking the user

    /// Whether pressing something spends money or deletes, as far as its name or the question it
    /// answers tells.
    fn risk_of(&mut self, hit: &Hit) -> Option<Risk> {
        if !ASKS.load(Ordering::Relaxed) || !(page::PRESSABLE.contains(&hit.role) || hit.role == "text") {
            return None;
        }
        // A link that only leads to another page does nothing yet.
        if let Some(to) = page::value_now(&hit.el).filter(|to| hit.role == "link" && to.starts_with("http")) {
            if bare(&to) != bare(&self.url()) {
                return None;
            }
        }
        risk::of(&hit.name).or_else(|| {
            let dialog = self.question()?;
            let (buttons, texts): (Vec<Node>, Vec<Node>) = self.uia.read(&dialog, false).ok()?.into_iter().partition(|n| n.role == Some("button"));
            let says_yes = buttons.len() > 1 && page::identity(&buttons[0].el) == page::identity(&hit.el);
            texts.iter().find_map(|n| risk::in_question(&n.name)).filter(|_| says_yes)
        })
    }

    /// What a key would press that carries a risk, and the words to ask about it.
    fn risk_of_key(&mut self, hwnd: HWND, chord: &Chord) -> Option<(Hit, Risk, String)> {
        if !ASKS.load(Ordering::Relaxed) || !matches!(chord.key, VK_RETURN | VK_SPACE | VK_DELETE) {
            return None;
        }
        let el = self.uia.focused(hwnd)?;
        let hit = Hit { role: page::role_now(&el), name: page::squeeze(&page::name_now(&el)), el };
        let presses = page::PRESSABLE.contains(&hit.role);
        if chord.key == VK_DELETE {
            let what = format!("Press Delete on “{}”?", cut(&hit.name, 80));
            return presses.then_some((hit, Risk::Deletes, what));
        }
        if presses {
            let what = format!("Press “{}”?", cut(&hit.name, 80));
            return self.risk_of(&hit).map(|risk| (hit, risk, what));
        }
        if chord.key != VK_RETURN || !matches!(hit.role, "input" | "combo") {
            return None;
        }
        // Enter in a field presses the button that sends its form, one of the next.
        let field = page::identity(&hit.el);
        let nodes = self.nodes(true).ok()?;
        let after = nodes.iter().skip_while(|n| page::identity(&n.el) != field).filter(|n| n.role == Some("button") && !n.name.is_empty());
        after.take(3).enumerate().find_map(|(i, n)| {
            let risk = risk::of(&n.name).filter(|risk| i == 0 || *risk == Risk::Spends)?;
            let hit = Hit { el: n.el.clone(), role: "button", name: n.name.clone() };
            Some((hit, risk, format!("Press Enter? It can press “{}”", cut(&n.name, 60))))
        })
    }

    /// Takes the turn for a key, once the user agrees to what it presses.
    fn take_keys_for(&mut self, hwnd: HWND, chord: &Chord) -> Result<Turn> {
        let turn = self.take_keys(hwnd)?;
        let Some((hit, risk, what)) = self.risk_of_key(hwnd, chord) else { return Ok(turn) };
        drop(turn);
        self.consent(&hit, risk, what, None)?;
        self.take_keys(hwnd)
    }

    /// Whether this only answers what the page asked back after a deletion that the user allowed.
    fn is_asked_back(&mut self, hit: &Hit, risk: Risk) -> bool {
        let page = self.visited();
        let Some(allowed) = self.allowed.as_mut().filter(|a| a.may_ask_back && a.risk == Risk::Deletes && risk == Risk::Deletes) else { return false };
        if allowed.at.elapsed() > Duration::from_secs(60) || allowed.page != page || allowed.others.contains(&page::identity(&hit.el)) {
            return false;
        }
        let nodes = self.nodes(true).unwrap_or_default();
        let Some(allowed) = &mut self.allowed else { return false };
        let is_new = questions(&nodes).any(|q| !allowed.questions.contains(q));
        if is_new {
            (allowed.label, allowed.may_ask_back) = (hit.label(), false);
        }
        is_new
    }

    /// Asks the user on the window before something with a risk, and waits for the answer.
    fn consent(&mut self, hit: &Hit, risk: Risk, what: String, near: Option<&str>) -> Result<()> {
        let label = hit.label();
        if self.agreed && self.allowed.as_ref().is_some_and(|a| a.label == label) || self.is_asked_back(hit, risk) {
            self.agreed = true;
            return Ok(());
        }
        let hwnd = self.ready()?;
        let place = self.bring_into_view(&hit.el).or_else(|| page::rect_now(&hit.el)).unwrap_or_else(|| win::window_rect(hwnd));
        let nodes = self.nodes(true)?;
        let others = nodes.iter().filter(|n| risk::of(&n.name).is_some()).map(|n| page::identity(&n.el)).collect();
        let questions = questions(&nodes).cloned().collect();
        let allowed = Allowed { label, risk, at: Instant::now(), page: self.visited(), others, questions, may_ask_back: true };
        let site = allowed.page.0.split("//").nth(1).and_then(|rest| rest.split('/').next()).unwrap_or_default().to_string();
        let near = near.map(|n| format!("Near “{}”", cut(n, 40)));
        let why = [near, Some(risk.words().into()), Some(site).filter(|s| !s.is_empty())].into_iter().flatten().collect::<Vec<String>>().join(" · ");

        // The user may take a while: nothing of Firefox is held meanwhile.
        let was_behind = self.behind.take().is_some();
        self.held = None;
        self.focus.give_back();
        self.wake();
        *self.signals.answer.lock().unwrap() = None;
        let ask = |s: &Session| {
            win::call_to(hwnd);
            s.overlay.ask(Question { what: what.clone(), why: why.clone() }, place, PATIENCE);
            Instant::now() + PATIENCE
        };
        let mut end = ask(self);
        let answer = loop {
            match self.sit_out("") {
                Ok(None) => {}
                Ok(Some(_)) => end = ask(self),
                Err(why) if self.paused => {
                    self.overlay.stop_asking();
                    return Err(Session::held_up(&why, "They were asked on it whether to do this step, and gave no answer: nothing was pressed, and no step after it was done. Send them again when you call."));
                }
                Err(why) => break Err(why),
            }
            let answered = self.signals.answer.lock().unwrap().take();
            if answered.is_some() || Instant::now() >= end {
                break Ok(answered);
            }
            // The user can turn the questions off elsewhere too, as on the window of another agent.
            if !ASKS.load(Ordering::Relaxed) {
                break Ok(Some(true));
            }
            if let Err(why) = self.halted().and_then(|_| self.hwnd()) {
                break Err(why);
            }
            sleep(30);
        };
        self.overlay.stop_asking();
        win::stop_flashing(hwnd);
        self.input = win::last_press();
        if answer != Ok(Some(true)) {
            self.refused = true;
            return Err(match answer {
                Err(why) => why,
                Ok(Some(_)) => REFUSED.into(),
                Ok(None) => "the user was asked on the window whether to do this, and gave no answer in 2 minutes. Nothing was pressed. Tell them, and repeat this step once they are there: it asks again".into(),
            });
        }
        if !page::is_gone(&hit.el) && page::squeeze(&page::name_now(&hit.el)) != hit.name {
            return Err(format!("{} changed while the user was asked about it: see", hit.label()));
        }
        self.allowed = Some(Allowed { at: Instant::now(), ..allowed });
        self.acted = Some((Instant::now(), self.input));
        self.agreed = true;
        if was_behind {
            self.behind = self.target.and_then(Behind::keep);
        }
        self.keep_hover();
        Ok(())
    }

    /// The same for a click, when there is a risk.
    fn consent_to(&mut self, hit: &Hit, step: &Step) -> Result<()> {
        let Some(risk) = self.risk_of(hit) else { return Ok(()) };
        self.consent(hit, risk, format!("Press “{}”?", cut(&hit.name, 80)), step.opt_str("near"))
    }

    // ------------------------------------------------------------ acting

    fn click(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let opener = self.rests.filter(|_| self.hovering);
        let mut did = self.click_once(step, out);
        // The page may have put it back somewhere else.
        if opener.is_none() && did.as_ref().is_err_and(|why| why.ends_with(GONE)) {
            did = self.click_once(step, out);
        }
        // While others use this Firefox, a click on what a hover opened is lost now and then.
        if opener.is_some() && (did.is_err() || self.leads_nowhere()) {
            (self.rests, self.hovering, self.held) = (opener, true, None);
            let mut said = String::new();
            let again = self.click_once(step, &mut said);
            if did.is_err() {
                out.push_str(&said);
                return again;
            }
        }
        did
    }

    /// Whether the link that was just clicked did nothing so far.
    fn leads_nowhere(&mut self) -> bool {
        let Some(page) = self.leaving.as_ref().filter(|from| from.expects).map(|from| from.page.clone()) else { return false };
        !(0..60).any(|_| self.loading() || self.visited() != page || { sleep(4); false })
    }

    fn click_once(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let hwnd = self.ready()?;
        self.keep_hover();
        let what = step.text(0, "what to click")?;
        let mut hit = self.resolve(&what, step, out)?;
        let button = match step.opt_str("button") {
            Some("right") => Button::Right,
            Some("middle") => Button::Middle,
            _ => Button::Left,
        };
        let count = step.opt_num("count").map_or(1, |n| n as u32);
        if step.flag("browser") && (button != Button::Left || count != 1) {
            return Err("Firefox's own controls take one plain click only".into());
        }
        if button == Button::Left {
            self.consent_to(&hit, step)?;
        }
        if let Some(editor) = self.uia.editor_of(&hit.el) {
            hit.el = editor;
        }
        let mut spot = if step.flag("browser") { page::rect_now(&hit.el) } else { self.bring_into_view(&hit.el) };
        // What a hover opened may have closed again, and comes back as new elements.
        for _ in 0..3 {
            let still = |r: RECT| page::rect_now(&hit.el).is_some_and(|now| page::same_rect(&now, &r));
            if !self.hovering || step.flag("browser") || spot.is_some_and(still) {
                break;
            }
            self.held = None;
            self.keep_hover();
            let named = format!("{}:{}", hit.role, hit.name);
            hit = self.resolve(if matches!(Target::parse(&what), Target::Number(_)) { &named } else { &what }, step, out)?;
            spot = self.bring_into_view(&hit.el);
        }
        if button == Button::Left {
            self.consent_to(&hit, step)?; // it can be another thing by now
        }
        // Fields and ticks lead nowhere, and other buttons of the mouse open no page here.
        let stays = page::is_field(hit.role) || button != Button::Left;
        let from = self.leave(page::value_now(&hit.el).filter(|_| hit.role == "link"));
        let label = hit.label();
        let question = if step.flag("browser") { "notification-popup" } else { "commonDialogWindow" };
        let answers = hit.role == "button" && (step.flag("browser") || self.is_asked()) && self.uia.is_within(&hit.el, question);
        let how = match spot {
            Some(r) if answers => {
                self.overlay.reach(centre(&r), "click", &label, Some(r));
                self.overlay.click();
                self.answer(hwnd, &hit)?
            }
            Some(r) if !step.flag("invoke") && !step.flag("browser") => {
                // A field for a file is a button with two texts.
                self.opens = self.is_blank(&hit) || hit.role == "button" && self.uia.children(&hit.el).len() == 2;
                if self.opens {
                    self.before = self.page_text();
                }
                let press = Press { doing: "click", detail: &label, button, count, mods: &[] };
                let opens = button == Button::Left && count == 1 && !self.agreed && page::is_closed(&hit.el);
                if opens && self.opens_for_pointer(hwnd, &hit, &r)? {
                    format!("opened {label} by pointing at it")
                } else {
                    let before = if opens { self.lines()? } else { Vec::new() };
                    match self.press(hwnd, &hit.el, &press)? {
                        None if opens => self.open_up(hwnd, &hit, &press, (from.page.clone(), before))?,
                        None => format!("clicked {label}"),
                        Some(over) => self.reach(hwnd, &hit, r, &press, &over)?,
                    }
                }
            }
            spot => {
                if let Some(r) = spot {
                    self.overlay.reach(centre(&r), "click", &label, Some(r));
                    self.overlay.click();
                }
                self.behind.iter().for_each(Behind::enable);
                let how = page::activate(&hit.el).ok_or(format!("{label} cannot be pressed, and is not in view to be clicked"))?;
                format!("{how} {label}")
            }
        };
        if !stays {
            self.left(from);
        }
        self.unsettled = true;
        out.push_str(&how);
        out.push('\n');
        Ok(Did::Acted)
    }

    /// Sees to it that a menu opens after a click, which a page that has just loaded can miss:
    /// presses it again when nothing on the page changed since `before`. Returns what was done.
    fn open_up(&mut self, hwnd: HWND, hit: &Hit, press: &Press, before: (Visit, Vec<Vec<String>>)) -> Result<String> {
        let (page, lines) = before;
        let changes = |s: &mut Session, within: u64| {
            let end = Instant::now() + Duration::from_millis(within);
            let mut since: Option<Instant> = None;
            while Instant::now() < end {
                sleep(30);
                if s.loading() || s.visited() != page || s.is_asked() || s.halted().is_err() {
                    return true;
                }
                let other = !page::is_closed(&hit.el) || s.lines().map_or(true, |now| now != lines);
                since = other.then(|| since.unwrap_or_else(Instant::now));
                if since.is_some_and(|at| at.elapsed() > Duration::from_millis(60)) {
                    return true;
                }
            }
            false
        };
        // A busy page answers late, and a second click would then close the menu again.
        let answers_late = |s: &mut Session| { win::wait_for_rest(hwnd, Duration::from_secs(2)); changes(s, 150) };
        if changes(self, 450) || answers_late(self) {
            return Ok(format!("clicked {}", press.detail));
        }
        self.press(hwnd, &hit.el, press)?;
        if !changes(self, 600) {
            page::activate(&hit.el);
            if !changes(self, 450) {
                return Ok(format!("clicked {}, which stays closed", press.detail));
            }
        }
        Ok(format!("clicked {} again: nothing came of the first click", press.detail))
    }

    /// Presses a button of an alert or another question of Firefox. Some take nothing before the
    /// window has had the focus, or has had it for a second. They get it, and the front with it.
    fn answer(&mut self, hwnd: HWND, hit: &Hit) -> Result<String> {
        let label = hit.label();
        let closes = |wait: u64| {
            sleep(wait);
            page::activate(&hit.el);
            (0..16).any(|_| { sleep(20); page::is_gone(&hit.el) })
        };
        self.behind.iter().for_each(Behind::enable);
        if !closes(0) {
            self.behind = None;
            let front = win::foreground();
            let mut turn = self.focus.take(hwnd)?;
            turn.enable();
            page::take_focus(&hit.el).map_err(err)?;
            let closed = closes(0) || closes(1200);
            self.give_front_back(front);
            if !closed {
                return Err(format!("{label} was pressed, but the question is still there"));
            }
        }
        Ok(format!("pressed {label}"))
    }

    /// Presses what lies under something else through accessibility, which the thing over it does
    /// not notice. Returns what was done.
    fn reach(&mut self, hwnd: HWND, hit: &Hit, r: RECT, press: &Press, over: &str) -> Result<String> {
        let label = hit.label();
        self.overlay.reach(centre(&r), press.doing, &label, Some(r));
        self.overlay.click();
        let done = match (press.button, press.count, hit.role) {
            (Button::Left, 1, "input") => page::take_focus(&hit.el).is_ok().then_some("focused"),
            (Button::Left, 1, _) => page::activate(&hit.el),
            _ => None,
        };
        if let Some(done) = done {
            return Ok(format!("{done} {label}, which lies under {over}"));
        }
        self.press_at(hwnd, &hit.el, centre(&r), r, press)?;
        Ok(format!("clicked {label}, with {over} over it: that may have got the click"))
    }

    fn hover(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        self.keep_hover();
        let hit = self.resolve(&step.text(0, "what to hover")?, step, out)?;
        let hwnd = self.ready()?;
        let r = self.bring_into_view(&hit.el).ok_or(format!("{} is not in view", hit.label()))?;
        let (x, y) = self.aim(hwnd, &hit.el, &r).unwrap_or_else(|over| {
            out.push_str(&format!("({over} lies over it)\n"));
            centre(&r)
        });
        self.overlay.reach((x, y), "hover", &hit.label(), Some(r));
        self.faded.around.clear(); // they belong to the last click
        self.rest_on(hwnd, (x, y))?;
        out.push_str(&format!("hovering {}\n", hit.label()));
        Ok(Did::Acted)
    }

    /// Moves the pointer to a point, and keeps open what that opens.
    fn rest_on(&mut self, hwnd: HWND, (x, y): (i32, i32)) -> Result<()> {
        self.focus.give_back();
        let held = Held::new(hwnd)?;
        self.pointer(hwnd, x - 2, y - 2)?;
        sleep(16);
        self.pointer(hwnd, x, y)?;
        self.hovering = true;
        self.held = Some(held);
        Ok(())
    }

    /// Whether a closed menu opens for the pointer alone: a click would close it again.
    fn opens_for_pointer(&mut self, hwnd: HWND, hit: &Hit, r: &RECT) -> Result<bool> {
        let Ok(at) = self.aim(hwnd, &hit.el, r) else { return Ok(false) };
        let lies_in_menu = self.hovering;
        self.overlay.reach(at, "click", &hit.label(), Some(*r));
        self.rest_on(hwnd, at)?;
        let opens = (0..15).any(|_| { sleep(10); !page::is_closed(&hit.el) });
        if !opens && !lies_in_menu {
            (self.hovering, self.held, self.entered) = (false, None, false);
        }
        Ok(opens)
    }

    fn fill(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let value = step.args.get(1).ok_or("fill needs what to put in the field")?;
        self.fill_in(&step.text(0, "which field")?, value, step, out)?;
        if step.flag("enter") {
            sleep(30);
            self.refill(out);
            let from = self.leave(None);
            let (hwnd, enter) = (self.hwnd()?, Chord::of(VK_RETURN));
            let turn = self.take_keys_for(hwnd, &enter)?;
            win::send_chord(hwnd, &enter)?;
            drop(turn);
            self.left(from);
        }
        Ok(Did::Acted)
    }

    /// Several fields at once: `{"Email":"a@b.c","Country":"Japan","Accept terms":true}`.
    fn form(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let fields = step.opts.filter(|f| !f.is_empty()).ok_or("form needs the fields, like {\"Email\":\"a@b.c\",\"Accept terms\":true}")?;
        let plain = Step { op: "form".into(), args: vec![], opts: None };
        for (name, value) in fields {
            self.halted()?;
            self.fill_in(name, value, &plain, out).map_err(|why| format!("{name:?}: {why}"))?;
        }
        Ok(Did::Acted)
    }

    /// Finds a field and fills it. Some pages swap a field for another once it is used: that one
    /// is filled then.
    fn fill_in(&mut self, name: &str, value: &Value, step: &Step, out: &mut String) -> Result<()> {
        // A box to tick can have the same name as a field for text.
        let ticks = value.is_boolean() || value.as_str().is_some_and(|v| v.contains(char::is_alphabetic) && on_or_off(v).is_some());
        let rather: &[&str] = if ticks { &["field"] } else { &[page::WRITABLE, "field"] };
        let hit = self.resolve_as(name, rather, step, out)?;
        match self.put(&hit, value, out) {
            Err(_) if page::is_gone(&hit.el) => {
                let other = self.resolve_as(name, rather, step, out)?;
                self.put(&other, value, out)
            }
            done => done,
        }
    }

    /// Some pages put a new, empty field in the place of one that was just filled: fills that one.
    /// Returns whether there was one.
    fn refill(&mut self, out: &mut String) -> bool {
        let (gone, kept): (Vec<Filled>, _) = std::mem::take(&mut self.filled).into_iter().partition(|f| page::is_gone(&f.el));
        self.filled = kept;
        let mut again = false;
        for old in gone {
            if old.name.is_empty() || self.url() != old.page {
                continue;
            }
            let Ok(nodes) = self.nodes(false) else { continue };
            let new = page::find(&nodes, Some("field"), &old.name, None).filter(|(n, count)| *count == 1 && n.name == old.name && n.value.is_none());
            let Some((n, _)) = new.filter(|(n, _)| matches!(n.role, Some("input" | "combo"))) else { continue };
            let hit = Hit { el: n.el.clone(), role: "input", name: old.name };
            if self.put_text(&hit, &old.text).is_ok() {
                out.push_str(&format!("filled {} again: the page had put a new one in its place\n", hit.label()));
                again = true;
            }
        }
        again
    }

    /// Whether this is a button with nothing in it: how Firefox describes a field for a colour.
    fn is_blank(&mut self, hit: &Hit) -> bool {
        let shows = |d: Element| page::text_within(&d, &hit.el).is_some_and(|t| t.contains(char::is_alphanumeric));
        hit.role == "button" && self.uia.children(&hit.el).is_empty() && !self.document().is_ok_and(shows)
    }

    /// Puts a value into a field of any kind.
    fn put(&mut self, hit: &Hit, value: &Value, out: &mut String) -> Result<()> {
        if unsafe { hit.el.CurrentIsPassword() }.is_ok_and(|b| b.as_bool()) {
            return Err("this is a password field: the user fills it in themselves".into());
        }
        if hit.role == "list" {
            return self.pick_all(hit, &choices(&[value]), out);
        }
        if let Some(colour) = value.as_str().and_then(colour).filter(|_| self.is_blank(hit)) {
            let answer = |dialog, nap: &dyn Fn(u64)| win::answer_colour_dialog(dialog, colour, nap);
            self.through_dialog(hit, "set", "takes no colour: no dialog for one came up", answer)?;
            out.push_str(&format!("filled {}\n", hit.label()));
            return Ok(());
        }
        // A rich text box can come without a role, but it takes the keyboard.
        let focusable = || unsafe { hit.el.CurrentIsKeyboardFocusable() }.is_ok_and(|b| b.as_bool());
        let is_switch = value.is_boolean() && page::toggles(&hit.el);
        if !(page::is_field(hit.role) || is_switch || hit.role == "text" && focusable()) {
            return Err(format!("{} is not a field: see lists the fields, or click it and type", hit.label()));
        }
        let text = match value {
            Value::String(s) => s.clone(),
            Value::Null | Value::Array(_) | Value::Object(_) => return Err("a field takes a text, a number, or true and false".into()),
            other => other.to_string(),
        };
        let editable = || {
            let value: Option<IUIAutomationValuePattern> = page::pattern(&hit.el, UIA_ValuePatternId);
            value.is_some_and(|v| unsafe { v.CurrentIsReadOnly() }.is_ok_and(|b| !b.as_bool()))
        };
        if value.is_boolean() || matches!(hit.role, "checkbox" | "radio") {
            let want = on_or_off(&text).ok_or(format!("{} takes true or false, not {:?}", hit.label(), cut(&text, 60)))?;
            if page::is_on(&hit.el) != want {
                let hwnd = self.ready()?;
                let label = hit.label();
                // Behind a styled box there is often a real one without any size.
                let clicked = self.bring_into_view(&hit.el).is_some() && self.press(hwnd, &hit.el, &Press::once("set", &label))?.is_none();
                if !clicked {
                    page::activate(&hit.el).ok_or(format!("{label} is not in view"))?;
                }
                if !(0..12).any(|_| page::is_on(&hit.el) == want || { sleep(25); false }) {
                    return Err(format!("{} did not change: something may lie over it, or the page refuses it", hit.label()));
                }
            }
            out.push_str(&format!("set {} {}\n", hit.label(), if want { "on" } else { "off" }));
            return Ok(());
        }
        let other = match hit.role {
            "date" => self.put_date(hit, &text).map(|_| None)?,
            "slider" => self.put_number(hit, &text)?,
            "combo" if !editable() => return self.choose(hit, &text, out),
            _ => {
                let other = self.put_text(hit, &text)?;
                let page = self.url();
                if !page::is_gone(&hit.el) {
                    self.filled.push(Filled { el: hit.el.clone(), name: hit.name.clone(), text, page });
                }
                other
            }
        };
        let note = other.map(|note| format!(", {note}")).unwrap_or_default();
        out.push_str(&format!("filled {}{note}\n", hit.label()));
        Ok(())
    }

    /// Returns a note when the slider shows another number, as when it moves in steps.
    fn put_number(&mut self, hit: &Hit, text: &str) -> Result<Option<String>> {
        let number: f64 = text.trim().parse().map_err(|_| format!("{} takes a number", hit.label()))?;
        if let Some(r) = self.bring_into_view(&hit.el) {
            self.overlay.reach(centre(&r), "set", &hit.label(), Some(r));
        }
        let range: IUIAutomationRangeValuePattern = page::pattern(&hit.el, UIA_RangeValuePatternId).ok_or("the slider takes no value: drag it")?;
        unsafe { range.SetValue(number) }.map_err(|_| {
            let (low, high) = unsafe { (range.CurrentMinimum().unwrap_or(0.0), range.CurrentMaximum().unwrap_or(0.0)) };
            format!("{} goes from {low} to {high}", hit.label())
        })?;
        let now = || unsafe { range.CurrentValue() }.unwrap_or(f64::NAN);
        let holds = (0..8).any(|_| (now() - number).abs() < 1e-6 || { sleep(25); false });
        Ok((!holds).then(|| which_shows(&now().to_string())))
    }

    /// A date or time field is a row of small fields in the order of the user's language. Each
    /// one is clicked and typed into.
    fn put_date(&mut self, hit: &Hit, text: &str) -> Result<()> {
        let moment = Moment::parse(text).ok_or("a date field takes 2026-03-04, 14:30 or 2026-03-04T14:30")?;
        let hwnd = self.ready()?;
        self.bring_into_view(&hit.el).ok_or(format!("{} is not in view", hit.label()))?;
        let mut parts = self.uia.of_kind(&hit.el, UIA_SpinnerControlTypeId);
        let half = self.uia.of_kind(&hit.el, UIA_EditControlTypeId).into_iter().find(|e| page::class_now(e).contains(page::DATE_PART));
        // Numbers are texts below their part, the half of the day is the value of its own.
        let shown = |s: &Session, part: &Element| match s.uia.children(part) {
            texts if texts.is_empty() => page::value_now(part).unwrap_or_default(),
            texts => texts.iter().map(page::name_now).collect(),
        };
        let type_into = |s: &mut Session, part: &Element, keys: &str| -> Result<()> {
            // Firefox forgets the first digit when the field loses the focus before the second,
            // as when a window opens at that moment.
            for again in [false, true, true, true] {
                let turn = s.focus.take(hwnd)?;
                if s.press(hwnd, part, &Press::once("type", &hit.label()))?.is_some() {
                    page::take_focus(part).map_err(err)?;
                }
                let _keys = s.take_keys(hwnd)?;
                if again {
                    // A part that still has the focus would add the digits to those it has.
                    win::send_chord(hwnd, &Chord::parse("Backspace")?)?;
                }
                win::type_text(hwnd, keys, LineBreak::Enter)?;
                drop(turn);
                // The low half of a digit's code is the digit, in Latin and in Arabic script.
                let number = |text: &str| text.chars().filter(|c| c.is_numeric()).fold(0, |n, c| n * 10 + (c as u32 & 15));
                // Only the half of the day is typed as a letter. Firefox writes AM by itself.
                let letter = |text: &str| match text.to_lowercase().chars().next() {
                    Some(c @ ('a' | 'p')) => keys.starts_with(c),
                    first => first.is_some_and(|c| c != '-'),
                };
                let holds = |text: String| keys.parse::<u32>().map_or_else(|_| letter(&text), |n| number(&text) == n);
                for _ in 0..12 {
                    sleep(20);
                    if holds(shown(s, part)) {
                        return Ok(());
                    }
                }
            }
            Err(format!("{} does not take {keys:?}", hit.label()))
        };
        if let Some((year, month, day)) = moment.date {
            if parts.len() < 3 {
                return Err(format!("{} takes no date", hit.label()));
            }
            let mut dates: Vec<Element> = parts.drain(..3).collect();
            // The year shows four signs even when empty. The other two tell what they go up to,
            // once they hold a number.
            let at = dates.iter().position(|p| shown(self, p).chars().count() >= 4).unwrap_or(2);
            let years = dates.remove(at);
            let highest = |part: &Element| {
                let range: Option<IUIAutomationRangeValuePattern> = page::pattern(part, UIA_RangeValuePatternId);
                range.and_then(|r| unsafe { r.CurrentMaximum() }.ok()).unwrap_or(f64::NAN)
            };
            if highest(&dates[0]).is_nan() {
                type_into(self, &dates[0], "01")?;
            }
            if highest(&dates[0]) > 12.0 {
                dates.reverse();
            }
            type_into(self, &dates[0], &format!("{month:02}"))?;
            type_into(self, &dates[1], &format!("{day:02}"))?;
            type_into(self, &years, &format!("{year:04}"))?;
        } else if parts.len() >= 3 && half.is_none() && shown(self, &parts[2]).chars().count() >= 4 {
            return Err(format!("{} needs a date too", hit.label()));
        }
        if let Some((hour, minute, second)) = moment.time {
            if parts.len() < 2 {
                return Err(format!("{} takes no time", hit.label()));
            }
            let shown_hour = if half.is_some() { (hour + 11) % 12 + 1 } else { hour };
            for (part, number) in parts.iter().zip([shown_hour, minute, second]) {
                type_into(self, part, &format!("{number:02}"))?;
            }
            if let Some(half) = &half {
                type_into(self, half, if hour < 12 { "a" } else { "p" })?;
            }
        }
        Ok(())
    }

    /// Whether a field holds a text, with all of its lines.
    fn holds(&self, el: &Element, text: &str) -> bool {
        let Some(now) = page::held(el) else { return false };
        if page::squeeze(&now) == page::squeeze(text) {
            return true;
        }
        // Firefox tells the lines of a rich text without anything between them. A reading keeps
        // them apart.
        let solid = |t: &str| t.split_whitespace().collect::<String>();
        let lines = |t: &str| t.lines().filter(|l| !l.trim().is_empty()).count();
        let shown = || self.uia.read(el, false).ok()?.into_iter().next()?.value;
        text.contains('\n') && solid(&now) == solid(text) && shown().is_some_and(|now| lines(&now) >= lines(text))
    }

    /// The same after a moment: the page takes one to report a new value back, a long one when
    /// Firefox is busy.
    fn holds_soon(&self, el: &Element, text: &str, tries: usize) -> bool {
        (0..tries).any(|i| {
            sleep(if i == 0 { 5 } else { 35 });
            self.holds(el, text)
        })
    }

    /// Returns a note when the field shows something else than the text, as when a page adds spaces
    /// to a phone number, or does not tell.
    fn put_text(&mut self, hit: &Hit, text: &str) -> Result<Option<String>> {
        let hwnd = self.ready()?;
        let before = page::held(&hit.el);
        let editor = self.uia.editor_of(&hit.el);
        let shows = editor.as_ref().unwrap_or(&hit.el);
        // A click first, as a person would: the field gets the focus and the page its events.
        let spot = self.bring_into_view(shows);
        let turn = self.focus.take(hwnd)?;
        if spot.is_some() {
            let over = self.press(hwnd, shows, &Press::once("type", &hit.label()))?;
            if over.is_some() || editor.is_some() {
                page::take_focus(&hit.el).map_err(err)?;
            }
            sleep(40);
        }
        // The hidden field of a code editor takes any value, and the editor does not notice.
        let set = editor.is_none() && page::set_value(&hit.el, text);
        if set && self.holds_soon(&hit.el, text, 8) {
            return Ok(None);
        }
        if spot.is_none() {
            return Err(format!("{} takes no text and is not in view to be typed into", hit.label()));
        }
        // Some fields are only a frame around the one that takes the text.
        let inner = self.uia.focused(hwnd).filter(|f| page::held(f).is_some() && self.uia.lies_in(f, &hit.el));
        drop(turn);
        if editor.is_some() {
            inner.ok_or(format!("{} does not take the cursor: click into it, then type", hit.label()))?;
            return self.put_code(hwnd, hit, text);
        }
        // Many editors change lines as they are typed, with indents, brackets or numbers, but not
        // when they are dropped.
        let ways: &[Way] = if inner.is_some() && text.contains('\n') { &[Way::Drop, Way::Type] } else { &[Way::Type] };
        let field = inner.unwrap_or_else(|| hit.el.clone());
        for way in ways {
            let mut turn = self.take_keys(hwnd)?;
            win::send_chord(hwnd, &Chord::parse("Ctrl+A")?)?;
            let _turn = if *way == Way::Type {
                // Enter alone would send what is in the box of a chat.
                self.type_all(hwnd, turn, text, LineBreak::ShiftEnter)?
            } else {
                win::send_chord(hwnd, &Chord::of(VK_DELETE))?;
                sleep(30);
                let Some(r) = page::rect_now(&field).filter(|r| self.in_view(r)) else { continue };
                turn.enable(); // or the drop does not land
                self.drop_on(hwnd, centre(&r), &Cargo::Text(text.into()))?;
                turn
            };
            if self.holds_soon(&field, text, 8) {
                return Ok(None);
            }
        }
        let shown = || page::held(&field);
        let as_it_was = || shown().is_some_and(|v| v.trim().is_empty() || Some(&v) == before.as_ref());
        if as_it_was() && self.holds_soon(&field, text, 20) {
            return Ok(None);
        }
        let now = shown().ok_or(format!("{} was typed into, but the page took it away: see", hit.label()))?;
        if now.trim().is_empty() || Some(&now) == before.as_ref() {
            return Err(format!("{} does not take {}: it shows {}", hit.label(), quoted(&cut(text, 60)), quoted(&cut(&now, 60))));
        }
        Ok(Some(which_shows(&now)))
    }

    /// Writes a text into a code editor, whose hidden field has the focus.
    fn put_code(&mut self, hwnd: HWND, hit: &Hit, text: &str) -> Result<Option<String>> {
        let _turn = self.take_keys(hwnd)?;
        win::send_chord(hwnd, &Chord::parse("Ctrl+A")?)?;
        win::send_chord(hwnd, &Chord::of(VK_DELETE))?;
        // Editors add indents and closing brackets to a text that is typed, but not to one that
        // takes the place of another, here of a single letter.
        let letter = if text.starts_with('x') { "y" } else { "x" };
        win::type_text(hwnd, letter, LineBreak::Enter)?;
        let typed = || page::held(&hit.el).is_some_and(|now| now.contains(letter));
        if !(0..20).any(|_| { sleep(15); typed() }) || !page::set_value(&hit.el, text) {
            return Err(format!("{} was emptied, but takes no text this way: click into it, then type", hit.label()));
        }
        Ok((!self.holds_soon(&hit.el, text, 4)).then(|| "a code editor that does not tell all it holds: shot shows it".into()))
    }

    fn select(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let hit = self.resolve_as(&step.text(0, "which list")?, &[page::CHOICES], step, out)?;
        if hit.role == "list" {
            self.pick_all(&hit, &choices(&step.args[1..]), out)?;
            return Ok(Did::Acted);
        }
        let want = step.text(1, "the choice")?;
        let from = self.leave(None);
        self.choose(&hit, &want, out)?;
        self.left(from);
        Ok(Did::Acted)
    }

    /// Picks exactly these choices of a list that is always open, as a person would: the first
    /// with a click, the others with Ctrl held.
    fn pick_all(&mut self, hit: &Hit, want: &[String], out: &mut String) -> Result<()> {
        if want.is_empty() {
            return Err(format!("{} needs one or several choices", hit.label()));
        }
        let hwnd = self.ready()?;
        for (i, want) in want.iter().enumerate() {
            let (_, choice, name) = self.best_choice(&hit.el, want).ok_or(format!("{} has no choice {want:?}", hit.label()))?;
            let label = format!("option {name:?}");
            self.bring_into_view(&choice).ok_or(format!("{label} is not in view"))?;
            let ctrl = [(VK_CONTROL, VK_LCONTROL)];
            let how = Press { mods: if i == 0 { &[] } else { &ctrl }, ..Press::once("select", &label) };
            if let Some(over) = self.press(hwnd, &choice, &how)? {
                return Err(format!("{over} lies over {label}"));
            }
            if !(0..12).any(|_| page::is_on(&choice) || { sleep(25); false }) {
                return Err(format!("{label} was clicked, but is not picked"));
            }
            out.push_str(&format!("selected {name:?} in {}\n", hit.label()));
        }
        Ok(())
    }

    /// The choice below an element whose name fits best: how well, and its name.
    fn best_choice(&self, from: &Element, want: &str) -> Option<(u8, Element, String)> {
        let mut best: Option<(u8, Element, String)> = None;
        for el in self.uia.of_kind(from, UIA_ListItemControlTypeId).into_iter().take(400) {
            let name = page::squeeze(&page::name_now(&el));
            let (n, w) = (name.to_lowercase(), want.to_lowercase());
            let score = if n == w { 3 } else if n.starts_with(&w) { 2 } else if n.contains(&w) { 1 } else { 0 };
            if score > best.as_ref().map_or(0, |b| b.0) {
                best = Some((score, el, name));
            }
        }
        best
    }

    /// Some pages open a list of their own instead of that of the field: clicks the choice there.
    fn pick_shown(&mut self, hwnd: HWND, name: &str) -> Result<()> {
        let end = Instant::now() + Duration::from_millis(1500);
        loop {
            let shown = self.nodes(true)?.into_iter().find(|n| n.role.is_some() && n.visible && page::squeeze(&n.name) == name);
            if let Some(choice) = shown {
                let label = format!("option {name:?}");
                self.bring_into_view(&choice.el).ok_or(format!("{label} is not in view"))?;
                return match self.press(hwnd, &choice.el, &Press::once("select", &label))? {
                    None => Ok(()),
                    Some(_) => page::activate(&choice.el).map(|_| ()).ok_or(format!("{label} could not be picked")),
                };
            }
            if Instant::now() >= end {
                return Err(format!("the choice {name:?} could not be picked: click the list, then click the choice"));
            }
            sleep(60);
        }
    }

    fn choose(&mut self, hit: &Hit, want: &str, out: &mut String) -> Result<()> {
        if let Some(r) = self.bring_into_view(&hit.el) {
            self.overlay.reach(centre(&r), "select", &hit.label(), Some(r));
        }
        let shown = |list: &Element| page::value_now(list).map(|v| page::squeeze(&v));
        let before = shown(&hit.el);
        let mut swapped: Option<Hit> = None;
        // The list closes with nothing chosen when something else happens in Firefox just then.
        for _ in 0..3 {
            let list = swapped.as_ref().unwrap_or(hit);
            let Some(choice) = self.pick(list, want)? else { continue };
            let taken = |now: Option<String>| now != before || now.is_none_or(|v| v == choice);
            if !(0..10).any(|_| taken(shown(&list.el)) || { sleep(25); false }) {
                continue;
            }
            // The page can put another list in its place, which does not have the choice.
            sleep(60);
            let nodes = if page::is_gone(&list.el) && !self.loading() { self.nodes(false)? } else { Vec::new() };
            let other = page::find(&nodes, Some("combo"), &hit.name, None).map(|(n, _)| n);
            match other.filter(|n| n.value.as_ref().is_some_and(|v| page::squeeze(v) != choice)) {
                Some(n) => swapped = Some(Hit { el: n.el.clone(), role: "combo", name: n.name.clone() }),
                None => {
                    out.push_str(&format!("selected {choice:?} in {}\n", hit.label()));
                    return Ok(());
                }
            }
        }
        Err(format!("{} still shows {:?}: click it, then click the choice", hit.label(), before.unwrap_or_default()))
    }

    /// Opens a list, picks the choice that fits best, and returns its name, or none when the list
    /// did not open.
    fn pick(&mut self, hit: &Hit, want: &str) -> Result<Option<String>> {
        let hwnd = self.ready()?;
        let list: IUIAutomationExpandCollapsePattern =
            page::pattern(&hit.el, UIA_ExpandCollapsePatternId).ok_or(format!("{} is not a list of choices: click it, then click the choice", hit.label()))?;
        // A click anywhere in this Firefox would close the list.
        let front = win::foreground();
        let mut turn = self.take_keys(hwnd)?;
        turn.enable(); // or the list does not open
        unsafe { list.Expand() }.map_err(err)?;
        let closed = || unsafe { list.CurrentExpandCollapseState() }.is_ok_and(|s| s == ExpandCollapseState_Collapsed);
        let root = self.uia.window(hwnd).map_err(err)?;
        let start = Instant::now();
        let choice = loop {
            match self.best_choice(&hit.el, want).or_else(|| self.best_choice(&root, want)) {
                Some(b) => break b,
                None if start.elapsed() > Duration::from_millis(700) && closed() => return Ok(None),
                None if start.elapsed() < Duration::from_secs(2) => sleep(60),
                None => {
                    let _ = unsafe { list.Collapse() };
                    return Err(format!("{} has no choice {want:?}", hit.label()));
                }
            }
        };
        if page::activate(&choice.1).is_none() {
            self.pick_shown(hwnd, &choice.2)?;
            return Ok(Some(choice.2));
        }
        sleep(40);
        self.strike(hwnd, "Enter")?;
        if !(0..12).any(|_| { sleep(25); closed() }) {
            // The Enter was lost. The list then goes back to what it was, a moment later.
            let _ = unsafe { list.Collapse() };
            sleep(100);
        }
        self.give_front_back(front);
        Ok(Some(choice.2))
    }

    fn type_keys(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let text = step.text(0, "the text")?;
        let hwnd = self.ready()?;
        self.focus_ready();
        if let Some(asked) = self.question().and_then(|q| self.uia.read(&q, false).ok()) {
            if !asked.iter().any(|n| n.role == Some("input")) {
                return Err(first_answer(&asked)); // a space would press its button
            }
        }
        self.overlay.say("type");
        let turn = if text.contains(['\n', '\r']) { self.take_keys_for(hwnd, &Chord::of(VK_RETURN))? } else { self.take_keys(hwnd)? };
        if page::password_has_focus(hwnd) {
            return Err("a password field has the focus: the user fills it in themselves".into());
        }
        let from = self.leave(None);
        let _turn = self.type_all(hwnd, turn, &text, LineBreak::Enter)?;
        if text.contains(['\n', '\r']) {
            self.left(from);
        } else {
            self.see_typed(hwnd, &text);
        }
        out.push_str(&format!("typed {} characters\n", text.chars().count()));
        Ok(Did::Acted)
    }

    /// Waits until the field with the focus shows the end of a typed text. A page takes longer for
    /// that on a busy computer, and some never tell or make something else of it.
    fn see_typed(&self, hwnd: HWND, text: &str) {
        let end: Vec<char> = text.trim_end().chars().rev().take(12).collect();
        let end: String = end.into_iter().rev().collect();
        let Some(el) = self.uia.focused(hwnd) else { return };
        let (mut last, mut since) = (None, Instant::now());
        while let Some(now) = page::held(&el).filter(|now| !now.contains(&end)) {
            if last.as_ref() != Some(&now) {
                (last, since) = (Some(now), Instant::now());
            }
            if since.elapsed() > Duration::from_millis(500) || self.halted().is_err() {
                return;
            }
            sleep(15);
        }
    }

    fn key(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let hwnd = self.ready()?;
        self.focus_ready();
        for i in 0..step.args.len().max(1) {
            let name = step.text(i, "a key such as Enter or Ctrl+A")?;
            let chord = Chord::parse(&name)?;
            if chord.closes_browser() {
                return Err(format!("{name} would close what the user has open: use the close step for Claude's own tab"));
            }
            self.overlay.say(&cut(&name, 16));
            let mut from = self.leave(None);
            from.tab = from.tab.filter(|_| chord.mods.is_empty()); // a shortcut may only switch tabs
            // Open and Save: the shortcuts that bring up a dialog of Windows.
            self.opens = chord.mods.contains(&(VK_CONTROL, VK_LCONTROL)) && matches!(chord.key.0 as u8, b'O' | b'S');
            if self.opens {
                self.before = self.page_text();
            }
            self.agreed = false;
            let turn = self.take_keys_for(hwnd, &chord)?;
            win::send_chord(hwnd, &chord)?;
            drop(turn);
            if matches!(chord.key, VK_RETURN | VK_SPACE | VK_F5) || !chord.mods.is_empty() {
                self.left(from);
            }
            sleep(25);
            out.push_str(&format!("pressed {name}\n"));
        }
        Ok(Did::Acted)
    }

    fn scroll(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let hwnd = self.ready()?;
        let Some(notches) = step.number(0) else {
            let hit = self.resolve(&step.text(0, "a number of notches, or what to bring into view")?, step, out)?;
            let r = self.bring_into_view(&hit.el).ok_or(format!("{} could not be scrolled into view", hit.label()))?;
            self.overlay.point(centre(&r), "scroll", &hit.label(), Some(r));
            out.push_str(&format!("scrolled to {}\n", hit.label()));
            return Ok(Did::Acted);
        };
        let over = match step.maybe(1) {
            Some(target) => {
                let hit = self.resolve(&target, step, out)?;
                self.bring_into_view(&hit.el).ok_or(format!("{} is not in view", hit.label()))?
            }
            None => page::rect_now(&self.panel()?).ok_or("the page has no place on the screen")?,
        };
        let (x, y) = centre(&over);
        self.overlay.point((x, y), "scroll", "", None);
        let turn = Turn::take(hwnd)?;
        let lift = win::uncover(hwnd, x, y);
        self.pointer(hwnd, x, y)?;
        win::wheel(hwnd, x, y, notches as i32, step.flag("sideways"))?;
        drop((lift, turn));
        // Firefox scrolls smoothly: let the page come to rest, or the next step aims at where
        // things were.
        let _ = self.settle(Duration::from_millis(1200));
        out.push_str(&format!("scrolled {notches}\n"));
        Ok(Did::Acted)
    }

    fn drag(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let from = self.resolve(&step.text(0, "what to drag")?, step, out)?;
        let to = self.resolve(&step.text(1, "where to drop it")?, step, out)?;
        let hwnd = self.ready()?;
        self.bring_into_view(&to.el);
        let start = self.bring_into_view(&from.el).ok_or(format!("{} is not in view", from.label()))?;
        let end = page::rect_now(&to.el).filter(|r| self.in_view(r)).ok_or(format!("{} and {} are not in view together", from.label(), to.label()))?;
        self.overlay.reach(centre(&start), "drag", &from.label(), Some(start));
        let _turn = self.take_keys(hwnd)?;
        self.pointer(hwnd, centre(&start).0, centre(&start).1)?;
        let mut shown = Instant::now();
        win::drag(hwnd, centre(&start), centre(&end), |x, y| {
            if shown.elapsed() > Duration::from_millis(45) {
                self.overlay.point((x, y), "drag", &from.label(), None);
                shown = Instant::now();
            }
        })?;
        self.rests = Some(centre(&end));
        out.push_str(&format!("dragged {} to {}\n", from.label(), to.label()));
        Ok(Did::Acted)
    }

    /// The files a step names from its second argument on.
    fn files_of(step: &Step) -> Result<Vec<String>> {
        let mut files = Vec::new();
        for i in 1..step.args.len() {
            let path = std::path::PathBuf::from(step.text(i, "a file")?);
            let full = std::path::absolute(&path).map_err(|e| e.to_string())?;
            if !full.is_file() {
                return Err(format!("no such file: {}", full.display()));
            }
            files.push(full.to_string_lossy().replace('/', "\\"));
        }
        if files.is_empty() {
            return Err(format!("{} needs a place on the page, then the file", step.op));
        }
        Ok(files)
    }

    /// Drops something from outside on a point of the page. Returns whether the page took it.
    fn drop_on(&mut self, hwnd: HWND, to: (i32, i32), cargo: &Cargo) -> Result<bool> {
        let path: Vec<(i32, i32)> = (0..=8).map(|i| (to.0 - 60 + 60 * i / 8, to.1 - 40 + 40 * i / 8)).collect();
        let _turn = Turn::take(hwnd)?;
        for _ in 0..3 {
            let _lift = win::uncover(hwnd, to.0, to.1);
            let took = drag::drop(hwnd, &path, cargo)?;
            if took || win::lies_at(hwnd, to.0, to.1) {
                return Ok(took);
            }
        }
        Err("another window keeps lying over the place for the drop: nothing was dropped".into())
    }

    /// Drops files on a point of the page. Returns whether the page took them.
    fn drop_files(&mut self, hwnd: HWND, to: (i32, i32), files: &[String]) -> Result<bool> {
        let old = self.url();
        if !self.drop_on(hwnd, to, &Cargo::Files(files.to_vec()))? {
            return Ok(false);
        }
        // Firefox opens a file that the page itself did not take: go back to the page then.
        for _ in 0..6 {
            sleep(50);
            if self.url().starts_with("file:") && !old.starts_with("file:") {
                self.toolbar("back-button", "Alt+Left", &mut String::new())?;
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Gives files to the page, dropped onto a file field or a drop zone. A button that opens a
    /// file dialog takes no drop: it is clicked, and the dialog answered.
    fn upload(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let files = Self::files_of(step)?;
        let hit = self.resolve(&step.text(0, "a file field, a drop zone or a button that picks a file")?, step, out)?;
        let hwnd = self.ready()?;
        let r = self.bring_into_view(&hit.el).ok_or(format!("{} is not in view", hit.label()))?;
        // Firefox shows a file field as a button with two texts: its label and the chosen file.
        if !matches!(hit.role, "button" | "link" | "menuitem") || self.uia.children(&hit.el).len() == 2 {
            let to = centre(&r);
            self.overlay.reach(to, "upload", &hit.label(), Some(r));
            if self.drop_files(hwnd, to, &files)? {
                out.push_str(&format!("dropped {} on {}\n", files.join(", "), hit.label()));
                return Ok(Did::Acted);
            }
            out.push_str(&format!("{} takes no drop, so it was clicked\n", hit.label()));
        }
        let answer = |dialog, nap: &dyn Fn(u64)| win::answer_file_dialog(dialog, &files, nap);
        self.through_dialog(&hit, "upload", "takes no file: it accepts no drop and opens no file dialog", answer)?;
        out.push_str(&format!("chose {} for {}\n", files.join(", "), hit.label()));
        Ok(Did::Acted)
    }

    /// Clicks what opens a dialog of Windows, and lets `answer` fill that out of sight. `none` says
    /// what it means when no dialog opens.
    fn through_dialog(&mut self, hit: &Hit, doing: &str, none: &str, answer: impl Fn(HWND, &dyn Fn(u64)) -> Result<()>) -> Result<()> {
        let hwnd = self.ready()?;
        self.bring_into_view(&hit.el).ok_or(format!("{} is not in view", hit.label()))?;
        let before = win::foreground();
        // Firefox opens the dialog only if the window still has the focus by then, and moves the
        // focus once more when the dialog closes.
        let mut turn = self.focus.take(hwnd)?;
        if self.press(hwnd, &hit.el, &Press::once(doing, &hit.label()))?.is_some() {
            page::activate(&hit.el);
        }
        // The dialog comes to the front when it opens, and Firefox when it closes.
        let nap = |ms: u64| {
            let now = win::foreground();
            if now != before && now.is_some_and(|h| win::belongs_to(h, hwnd)) {
                win::give_back(before);
            }
            win::stop_flashing(hwnd);
            sleep(ms);
        };
        let end = Instant::now() + Duration::from_secs(4);
        let dialog = loop {
            match win::dialog_of(hwnd) {
                Some(d) => break d,
                None if Instant::now() < end => nap(5),
                None => return Err(format!("{} {none}", hit.label())),
            }
        };
        turn.enable();
        // Out of sight in its own place: Windows opens the user's next dialog where this one was.
        win::veil(dialog, true);
        let answered = answer(dialog, &nap);
        if win::is_open(dialog) {
            win::dismiss(dialog);
        }
        (0..15).for_each(|_| nap(20));
        answered
    }

    /// A click on a point of the last picture, for what has no name: a canvas, a map, a chart.
    fn mouse(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let (px, py) = (step.number(0).ok_or("mouse needs x and y")?, step.number(1).ok_or("mouse needs x and y")?);
        let taken = self.picture.as_ref().ok_or("take a picture first with shot: x and y are points of it")?;
        let far_end = step.number(2).zip(step.number(3));
        let (width, height) = taken.size;
        // Beside the page lie the tabs and buttons of Firefox.
        let is_on = |(px, py): (f64, f64)| (0.0..width as f64).contains(&px) && (0.0..height as f64).contains(&py);
        if ![Some((px, py)), far_end].into_iter().flatten().all(is_on) {
            return Err(format!("the point is not on the picture, which is {width}x{height}"));
        }
        let (left, top, k) = (taken.left, taken.top, taken.scale);
        let on_screen = |px: f64, py: f64| (left + (px as f32 / k) as i32, top + (py as f32 / k) as i32);
        let (x, y) = on_screen(px, py);
        let hwnd = self.ready()?;
        if far_end.is_none() && !step.flag("move") {
            if let Some(el) = self.uia.control_at(hwnd, (x, y)) {
                let hit = Hit { role: page::role_now(&el), name: page::squeeze(&page::name_now(&el)), el };
                self.consent_to(&hit, step)?;
            }
        }
        let from = self.leave(None);
        self.overlay.reach((x, y), if far_end.is_some() { "drag" } else { "click" }, "a point of the picture", None);
        let _turn = self.take_keys(hwnd)?;
        self.pointer(hwnd, x, y)?;
        sleep(10);
        if let Some((tx, ty)) = far_end {
            let to = on_screen(tx, ty);
            win::drag(hwnd, (x, y), to, |x, y| self.overlay.point((x, y), "drag", "", None))?;
            out.push_str(&format!("dragged from {px},{py} to {tx},{ty} of the picture\n"));
        } else if step.flag("move") {
            out.push_str(&format!("moved to the point {px},{py} of the picture\n"));
        } else {
            self.overlay.click();
            win::click(hwnd, x, y, Button::Left, step.opt_num("count").map_or(1, |n| n as u32), &[])?;
            self.left(from);
            out.push_str(&format!("clicked the point {px},{py} of the picture\n"));
        }
        self.unsettled = true;
        Ok(Did::Acted)
    }

    fn shot(&mut self, step: &Step, reply: &mut Reply) -> Result<Did> {
        let hwnd = self.hwnd()?;
        win::unminimize(hwnd);
        if win::is_hidden(hwnd) {
            // Firefox stops painting a window nobody can see. Lift it, without the focus.
            win::raise(hwnd, false);
            sleep(350);
        }
        let area = match step.maybe(0) {
            Some(target) => {
                let hit = self.resolve(&target, step, &mut reply.text)?;
                let r = self.bring_into_view(&hit.el).ok_or(format!("{} is not in view", hit.label()))?;
                let m = (24.0 * win::scale_of(hwnd)) as i32;
                Some(RECT { left: r.left - m, top: r.top - m, right: r.right + m, bottom: r.bottom + m })
            }
            None if step.flag("window") => None,
            None => self.panel().ok().and_then(|p| page::rect_now(&p)),
        };
        sleep(60);
        let (mut picture, mut left, mut top) = win::capture(hwnd)?;
        if let Some(r) = area {
            picture = picture.crop(r.left - left, r.top - top, r.right - r.left, r.bottom - r.top);
            (left, top) = (r.left.max(left), r.top.max(top));
        }
        if picture.width == 0 || picture.height == 0 {
            return Err("nothing to take a picture of".into());
        }
        let (mut picture, k) = picture.fit(step.opt_num("max").map_or(1400, |n| (n as usize).clamp(200, 4000)));
        self.picture = Some(Taken { left, top, scale: k, size: (picture.width, picture.height) });
        if step.flag("marks") {
            let marks: Vec<_> = self
                .nodes(true)?
                .iter()
                .filter(|n| n.visible && n.role.is_some() && !(n.in_control && n.name.is_empty()))
                .map(|n| {
                    let at = |v: i32, from: i32| (v - from) as f32 * k;
                    (self.refs.number(n), [at(n.rect.left, left), at(n.rect.top, top), at(n.rect.right, n.rect.left), at(n.rect.bottom, n.rect.top)])
                })
                .collect();
            picture.draw(|canvas| paint::marks(canvas, &marks, paint::colour_of(self.slot.number)));
        }
        reply.text.push_str(&format!("picture {}x{}: [\"mouse\",x,y] clicks a point of it\n", picture.width, picture.height));
        let jpeg = picture.jpeg(82)?;
        if let Some(file) = step.opt_str("file") {
            let path = std::path::absolute(file).map_err(|e| e.to_string())?.with_extension("jpg");
            std::fs::write(&path, jpeg).map_err(|e| format!("could not write {}: {e}", path.display()))?;
            reply.text.push_str(&format!("saved as {}\n", path.display()));
        } else {
            reply.pictures.push(jpeg);
        }
        Ok(Did::Read)
    }

    /// Points something out to the user on the page, with a few words.
    fn show(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let hit = self.resolve(&step.text(0, "what to show the user")?, step, out)?;
        let r = self.bring_into_view(&hit.el).ok_or(format!("{} is not in view", hit.label()))?;
        self.overlay.note(&step.maybe(1).unwrap_or_default());
        self.overlay.show(centre(&r), &hit.label(), r);
        out.push_str(&format!("showing {} to the user\n", hit.label()));
        Ok(Did::Told)
    }

    // ------------------------------------------------------------ windows, tabs and addresses

    fn pick_profile(&self) -> Result<win::Profile> {
        let all = win::profiles();
        if all.is_empty() {
            return Err("Firefox is not running: ask the user to open it".into());
        }
        if let Some(want) = &self.profile {
            let want = want.to_lowercase();
            let mut found = all.iter().filter(|p| p.name.to_lowercase().contains(&want) || p.pid.to_string() == want);
            return match (found.next(), found.next()) {
                (Some(p), None) => Ok(p.clone()),
                _ => Err(format!("no single open profile matches {want:?}. Open: {}", names(&all))),
            };
        }
        match all.as_slice() {
            [one] => Ok(one.clone()),
            _ => Err(format!(
                "several Firefox profiles are open: {}. Ask the user which one Claude should use, then run [\"profile\",\"its name\"]",
                names(&all)
            )),
        }
    }

    /// Opens Claude's own window, in the user's profile, without taking the focus.
    fn open_window(&mut self, url: &str, out: &mut String) -> Result<()> {
        let profile = self.pick_profile()?;
        // One at a time, or two agents could take the same new window for theirs.
        let turn = Turn::take(profile.remote)?;
        let before: Vec<isize> = win::windows().iter().map(|w| w.hwnd.0 as isize).collect();
        let front = win::foreground();
        let answered = win::hand_over(&profile, "-new-window", url)?;
        let end = Instant::now() + Duration::from_secs(8);
        let hwnd = loop {
            let new = answered
                .filter(|h| !before.contains(&(h.0 as isize)))
                .or_else(|| win::windows().into_iter().find(|w| w.pid == profile.pid && !before.contains(&(w.hwnd.0 as isize))).map(|w| w.hwnd));
            match new {
                Some(h) => break h,
                None if Instant::now() < end => sleep(10),
                None => return Err("Firefox opened no window. It may be waiting to restart after an update".into()),
            }
        };
        win::mark(hwnd, Some(self.slot.number));
        // Firefox first shows the window at the size and place of the user's. It stays out of sight
        // until it has its own.
        win::veil(hwnd, true);
        let end = Instant::now() + Duration::from_secs(2);
        while !win::is_shown(hwnd) && Instant::now() < end {
            sleep(2);
        }
        self.give_front_back(front);
        win::note_home(hwnd);
        let scale = win::scale_of(hwnd);
        let work = win::work_area();
        let (w, h, place) = self.cfg.window.unwrap_or((
            ((1180.0 * scale) as i32).min((work.right - work.left) * 2 / 3),
            ((860.0 * scale) as i32).min((work.bottom - work.top) * 9 / 10),
            None,
        ));
        let aside = (40.0 * scale) as i32 * self.slot.number as i32;
        let (x, y) = place.map_or_else(|| corner(self.slot.number, &work, (w, h), scale), |(x, y)| (x + aside, y + aside));
        win::place(hwnd, Some((x, y, w, h)), None);
        // The new window takes the focus inside Firefox on its way up: no keys until then.
        win::calm(hwnd, || self.give_front_back(front));
        // Firefox places a new window once more while it starts.
        for _ in 0..4 {
            let r = win::window_rect(hwnd);
            let off = [r.left - x, r.top - y, r.right - r.left - w, r.bottom - r.top - h];
            if off.iter().all(|d| d.abs() <= 2) {
                break;
            }
            win::place(hwnd, Some((x, y, w, h)), None);
            sleep(60);
        }
        self.own = Some(hwnd);
        self.switch_to(hwnd);
        win::unveil(hwnd);
        drop(turn);
        self.acted = Some((Instant::now(), win::last_press()));
        self.stayed = !self.loaded(&Default::default(), url) && !url.starts_with("about:");
        self.give_front_back(front);
        out.push_str(&format!("opened Claude's own window in the profile {:?}\n", profile.name));
        Ok(())
    }

    /// Sends the open tab to an address and waits for the page.
    fn visit(&mut self, url: &str) -> Result<()> {
        let old = self.visited();
        for _ in 0..3 {
            let bar = self.navigate(url)?;
            let moved = self.loaded(&old, url);
            self.stayed = !moved && !url.contains('#');
            // The space at the end still stands there when the Enter was lost.
            let lost = page::value_now(&bar).is_some_and(|v| v.ends_with(' '));
            let left_out = self.document().is_err() && !self.is_asked();
            if moved || !lost && !left_out {
                break;
            }
        }
        Ok(())
    }

    /// Types an address into the address bar, and returns the bar.
    fn navigate(&mut self, url: &str) -> Result<Element> {
        let hwnd = self.ready()?;
        let root = self.uia.window(hwnd).map_err(err)?;
        let bar = self.uia.by_id(&root, "urlbar-input").ok_or("this window has no address bar")?;
        let shown = url.trim_start_matches("https://").trim_start_matches("www.");
        let _turn = self.focus.take(hwnd)?;
        let r = page::rect_now(&bar).ok_or("this window has no address bar")?;
        self.press_at(hwnd, &bar, centre(&r), r, &Press::once("go to", shown))?;
        sleep(70);
        let value: IUIAutomationValuePattern = page::pattern(&bar, UIA_ValuePatternId).ok_or("the address bar takes no text")?;
        // On the results of a search engine the bar can stand on that engine, and then searches for
        // any address. Backspace in the empty bar ends that.
        unsafe { value.SetValue(&"".into()) }.map_err(err)?;
        self.strike(hwnd, "Backspace")?;
        // Firefox completes an address from the history (`page` to `page?id=1`), but not one that
        // ends with a space.
        unsafe { value.SetValue(&format!("{url} ").as_str().into()) }.map_err(err)?;
        self.acted = Some((Instant::now(), win::last_press()));
        self.before = None;
        self.filled.clear();
        sleep(30);
        self.strike(hwnd, "Enter")?;
        Ok(bar)
    }

    fn go(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let url = win::clean_url(&step.text(0, "an address")?)?;
        if self.hwnd().is_err() {
            self.open_window(&url, out)?;
        } else {
            self.visit(&url)?;
        }
        Ok(Did::Acted)
    }

    fn tab_strip(&mut self) -> Result<Vec<Element>> {
        let root = self.uia.window(self.hwnd()?).map_err(err)?;
        let strip = self.uia.by_id(&root, "tabbrowser-tabs").unwrap_or(root);
        Ok(self.uia.of_kind(&strip, UIA_TabItemControlTypeId))
    }

    fn tabs(&mut self, out: &mut String) -> Result<Did> {
        for (i, tab) in self.tab_strip()?.iter().enumerate() {
            let selected = page::pattern::<IUIAutomationSelectionItemPattern>(tab, UIA_SelectionItemPatternId)
                .is_some_and(|p| unsafe { p.CurrentIsSelected() }.is_ok_and(|b| b.as_bool()));
            out.push_str(&format!("{}. {}{}\n", i + 1, cut(&page::name_now(tab), 90), if selected { "  (open)" } else { "" }));
        }
        Ok(Did::Read)
    }

    fn tab(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let want = step.text(0, "a tab number or part of its title")?;
        let tabs = self.tab_strip()?;
        let tab = match want.parse::<usize>() {
            Ok(n) => tabs.into_iter().nth(n.wrapping_sub(1)),
            Err(_) => titled(tabs, page::name_now, &want).into_iter().next(),
        }
        .ok_or(format!("no tab {want:?}: tabs lists them"))?;
        let pick: IUIAutomationSelectionItemPattern = page::pattern(&tab, UIA_SelectionItemPatternId).ok_or("this tab cannot be selected")?;
        unsafe { pick.Select() }.map_err(err)?;
        out.push_str(&format!("switched to the tab {:?}\n", cut(&page::name_now(&tab), 80)));
        sleep(120);
        self.panel = None;
        self.last.clear();
        Ok(Did::Acted)
    }

    /// A new tab in the window in use.
    fn open(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let url = win::clean_url(&step.text(0, "an address")?)?;
        if self.hwnd().is_err() {
            return self.go(step, out);
        }
        let hwnd = self.ready()?;
        let before = page::identity(&self.panel()?);
        self.strike(hwnd, "Ctrl+T")?;
        let end = Instant::now() + Duration::from_secs(3);
        loop {
            sleep(50);
            self.panel = None;
            if self.panel().is_ok_and(|p| page::identity(&p) != before) {
                break;
            }
            if Instant::now() >= end {
                return Err("Firefox opened no new tab".into());
            }
        }
        self.visit(&url)?;
        out.push_str("opened a new tab\n");
        Ok(Did::Acted)
    }

    fn close(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let hwnd = self.hwnd()?;
        if !self.is_mine(hwnd) {
            return Err("this window is the user's: Claude closes only tabs of its own window".into());
        }
        // Firefox closes the window with its last tab. A pop-up shows no tabs.
        if step.maybe(0).as_deref() == Some("window") || self.tab_strip()?.len() <= 1 {
            win::close(hwnd);
            self.overlay.rest();
            if self.own != Some(hwnd) {
                out.push_str("closed the window\n");
                return Ok(Did::Acted);
            }
            (self.own, self.target, self.panel) = (None, None, None);
            out.push_str("closed Claude's window\n");
            return Ok(Did::Read);
        }
        let mut close = Chord::of(windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(b'W' as u16));
        close.mods.push((VK_CONTROL, VK_LCONTROL));
        let turn = self.take_keys(hwnd)?;
        win::send_chord(hwnd, &close)?;
        drop(turn);
        sleep(250);
        self.panel = None;
        self.last.clear();
        out.push_str("closed the tab\n");
        Ok(if win::is_open(hwnd) { Did::Acted } else { Did::Read })
    }

    /// Back, forward and reload, through the toolbar buttons.
    fn toolbar(&mut self, id: &str, key: &str, out: &mut String) -> Result<Did> {
        let hwnd = self.ready()?;
        self.filled.clear();
        let old = self.visited();
        let root = self.uia.window(hwnd).map_err(err)?;
        let what = id.trim_end_matches("-button");
        if let Some(button) = self.uia.by_id(&root, id) {
            // Firefox turns reload off for most of a second after a page came.
            let works = || unsafe { button.CurrentIsEnabled() }.is_ok_and(|b| b.as_bool());
            if !(0..40).any(|_| works() || { sleep(25); false }) {
                return Err(format!("{what} leads nowhere in this tab now"));
            }
            self.behind.iter().for_each(Behind::enable);
            page::activate(&button);
        } else {
            self.strike(hwnd, key)?;
        }
        self.loaded(&old, "");
        out.push_str(&format!("{what}\n"));
        Ok(Did::Acted)
    }

    fn list_windows(&mut self, out: &mut String) -> Result<Did> {
        let profiles = win::profiles();
        let all = win::windows();
        if all.is_empty() {
            out.push_str("no Firefox window is open\n");
        }
        for (i, w) in all.iter().enumerate() {
            let profile = profiles.iter().find(|p| p.pid == w.pid).map_or("?", |p| p.name.as_str());
            let mark = match self.is_mine(w.hwnd) {
                true if self.own != Some(w.hwnd) => "  (opened by what Claude did)",
                true => "  (Claude's own)",
                false => "",
            };
            let used = match win::agent_in(w.hwnd) {
                _ if self.target == Some(w.hwnd) => "  (in use)",
                Some(n) if n != self.slot.number => "  (another agent works here)",
                _ => "",
            };
            out.push_str(&format!("{}. {}  [profile {profile}]{mark}{used}\n", i + 1, cut(&w.title, 90)));
        }
        Ok(Did::Read)
    }

    fn use_window(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let want = step.text(0, "a window number, part of a title, \"own\" or \"new\"")?;
        if want == "own" {
            let own = self.own.filter(|h| win::is_open(*h)).ok_or("Claude has no window of its own yet: go opens one")?;
            self.switch_to(own);
            out.push_str("using Claude's own window\n");
            return Ok(Did::Acted);
        }
        if want == "new" {
            // It may still be on its way.
            self.follow();
            if self.guests.is_empty() && self.in_new_tab {
                return Ok(Did::Acted); // the report tells that it is in use already
            }
            if self.guests.is_empty() {
                self.look_around(Duration::from_millis(1500), out);
            }
            let window = *self.guests.last().ok_or("no new window opened. A new tab is in use by itself: tabs and windows list what is there")?;
            self.switch_to(window);
            self.loaded(&Default::default(), "");
            out.push_str(&format!("using the new window {:?}\n", cut(&win::text_of(window), 80)));
            return Ok(Did::Acted);
        }
        let all = win::windows();
        let found = match want.parse::<usize>() {
            Ok(n) => all.get(n.wrapping_sub(1)).cloned().into_iter().collect(),
            Err(_) => titled(all.clone(), |w| w.title.clone(), &want),
        };
        let [window] = found.as_slice() else {
            let titles: Vec<String> = all.iter().enumerate().map(|(i, w)| format!("{}. {}", i + 1, cut(&w.title, 70))).collect();
            return Err(format!("{} windows match {want:?}. Open: {}", found.len(), titles.join(" | ")));
        };
        if win::agent_in(window.hwnd).is_some_and(|n| n != self.slot.number) {
            return Err("another agent works in this window: open one of your own with go".into());
        }
        self.switch_to(window.hwnd);
        let whose = if self.is_mine(window.hwnd) { "Claude's own" } else { "the user's" };
        out.push_str(&format!("using {whose} window {:?}\n", cut(&window.title, 80)));
        Ok(Did::Acted)
    }

    fn window(&mut self, step: &Step, out: &mut String) -> Result<Did> {
        let hwnd = self.hwnd()?;
        if step.opts.is_some() && !self.is_mine(hwnd) {
            return Err("this window is the user's: Claude moves only its own".into());
        }
        let now = win::window_rect(hwnd);
        let get = |key: &str, default: i32| step.opt_num(key).map_or(default, |n| n as i32);
        if ["x", "y", "width", "height"].iter().any(|k| step.opt(k).is_some()) {
            let (w, h) = (get("width", now.right - now.left).max(400), get("height", now.bottom - now.top).max(300));
            win::place(hwnd, Some((get("x", now.left), get("y", now.top), w, h)), None);
            self.cfg.window = Some((w, h, Some((get("x", now.left), get("y", now.top)))));
            sleep(150);
        }
        if let Some(pin) = step.opt("pin").and_then(Value::as_bool) {
            self.cfg.pin = if pin { Pin::Always } else { Pin::Never };
            win::place(hwnd, None, Some(if pin { windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST } else { HWND_NOTOPMOST }));
            self.overlay.attach(hwnd, false);
        }
        let r = win::window_rect(hwnd);
        out.push_str(&format!("window at x {} y {}, {} wide, {} high\n", r.left, r.top, r.right - r.left, r.bottom - r.top));
        Ok(Did::Read)
    }

    fn step(&mut self, step: &Step, reply: &mut Reply) -> Result<Did> {
        (self.behind, self.rested, self.agreed) = (None, None, false);
        // A list or a dialog does not open, and nothing can be dropped, while the window is kept
        // behind: those steps see to it themselves.
        const ACTS: &[&str] = &["go", "open", "tab", "close", "back", "forward", "reload", "click", "hover", "type", "key", "scroll"];
        if !LOOKS_ELSEWHERE.contains(&step.op.as_str()) {
            self.follow();
            self.tell_of_tab(&mut reply.text);
        }
        if USES_THE_PAGE.contains(&step.op.as_str()) {
            if !self.hangs.is_empty() {
                self.outlast();
            }
            if !self.hangs.is_empty() {
                return Err(HANGS.into());
            }
            // Many sites show their buttons before the scripts that listen to them have started.
            let is_new = self.young.take().is_some_and(|came| came.elapsed() < Duration::from_secs(5));
            if let Some(hwnd) = self.target.filter(|_| is_new) {
                win::wait_for_rest(hwnd, Duration::from_millis(1500));
            }
            if self.document().is_ok_and(|d| page::identity(&d) != self.faded.page) {
                self.look_closer(); // what is see-through before the step, and what after it
            }
        }
        if ACTS.contains(&step.op.as_str()) {
            self.behind = self.target.and_then(Behind::keep);
        }
        let out = &mut reply.text;
        match step.op.as_str() {
            "see" => self.see(step, out),
            "read" => self.read(step, out),
            "wait" => self.wait(step, out, false),
            "gone" => self.wait(step, out, true),
            "url" => {
                self.hwnd()?;
                self.fresh(out);
                // Firefox starts to describe its pages when it is first asked about them.
                let end = Instant::now() + Duration::from_millis(1500);
                while self.url().is_empty() && Instant::now() < end {
                    self.panel = None;
                    sleep(60);
                }
                out.push_str(&format!("{}\n", self.page_line()));
                Ok(Did::Read)
            }
            "click" => self.click(step, out),
            "hover" => self.hover(step, out),
            "fill" => self.fill(step, out),
            "select" => self.select(step, out),
            "type" => self.type_keys(step, out),
            "key" => self.key(step, out),
            "form" => self.form(step, out),
            "scroll" => self.scroll(step, out),
            "drag" => self.drag(step, out),
            "upload" => self.upload(step, out),
            "mouse" => self.mouse(step, out),
            "shot" => self.shot(step, reply),
            "links" => self.links(step, out),
            "show" => self.show(step, out),
            "say" => {
                self.overlay.note(&step.text(0, "a few words for the user")?);
                Ok(Did::Told)
            }
            "go" => self.go(step, out),
            "open" => self.open(step, out),
            "tabs" => self.tabs(out),
            "tab" => self.tab(step, out),
            "close" => self.close(step, out),
            "back" => self.toolbar("back-button", "Alt+Left", out),
            "forward" => self.toolbar("forward-button", "Alt+Right", out),
            "reload" => self.toolbar("reload-button", "F5", out),
            "windows" => self.list_windows(out),
            "use" => self.use_window(step, out),
            "window" => self.window(step, out),
            "profiles" => {
                let all = win::profiles();
                out.push_str(&if all.is_empty() { "Firefox is not running\n".into() } else { format!("open profiles: {}\n", names(&all)) });
                Ok(Did::Read)
            }
            "profile" => {
                self.profile = Some(step.text(0, "a profile name")?);
                let profile = self.pick_profile()?;
                out.push_str(&format!("Claude's window will open in the profile {:?}\n", profile.name));
                Ok(Did::Read)
            }
            "sleep" => {
                self.held = None;
                let end = Instant::now() + Duration::from_secs_f64(step.number(0).unwrap_or(1.0).clamp(0.0, 60.0));
                while Instant::now() < end && self.halted().is_ok() {
                    sleep(50.min((end - Instant::now()).as_millis() as u64));
                }
                Ok(Did::Acted)
            }
            "done" => {
                if let Some(hwnd) = self.target.filter(|h| self.is_mine(*h) && win::fills_screen(*h)) {
                    self.strike(hwnd, "Escape")?;
                    (0..40).any(|_| { sleep(20); !win::fills_screen(hwnd) });
                }
                self.let_go();
                if step.maybe(0).as_deref() == Some("close") {
                    self.close_all();
                    reply.closed = true;
                }
                out.push_str("done\n");
                Ok(Did::Read)
            }
            other => Err(format!(
                "unknown step {other:?}. Steps: see read links wait gone url click hover fill form select type key scroll drag upload shot mouse go open tabs tab close back forward reload windows use window profiles profile say show sleep done"
            )),
        }
    }
}

/// Where the window of an agent opens: each of the first four in its own corner of the free
/// part of the screen, so that a good part of every window can be seen, the next four a bit
/// further in, and so on.
fn corner(slot: usize, work: &RECT, size: (i32, i32), scale: f32) -> (i32, i32) {
    let margin = ((20 + 44 * (slot / 4 % 4)) as f32 * scale) as i32;
    let x = if slot % 2 == 0 { work.left + margin } else { work.right - size.0 - margin };
    let y = if slot % 4 < 2 { work.top + margin } else { work.bottom - size.1 - margin };
    (x.max(work.left), y.max(work.top))
}

fn names(profiles: &[win::Profile]) -> String {
    profiles.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", ")
}

fn push_lines(out: &mut String, lines: &[String], most: usize) {
    for line in lines.iter().take(most) {
        out.push_str(&cut(line, 700));
        out.push('\n');
    }
    if lines.len() > most {
        out.push_str(&format!("({} more lines: see with a pattern narrows it down)\n", lines.len() - most));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry() {
        assert_eq!(parse_geometry("1200x800"), Some((1200, 800, None)));
        assert_eq!(parse_geometry(" 1200X800+40+-10 "), Some((1200, 800, Some((40, -10)))));
        assert_eq!(parse_geometry("10x10"), None);
        assert_eq!(parse_geometry("wide"), None);
    }

    #[test]
    fn every_agent_opens_in_a_place_of_its_own() {
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        let places: Vec<_> = (0..16).map(|slot| corner(slot, &work, (1180, 860), 1.0)).collect();
        assert_eq!(&places[..4], &[(20, 20), (720, 20), (20, 160), (720, 160)]);
        for (i, place) in places.iter().enumerate() {
            assert!(!places[..i].contains(place), "agent {i}");
            assert!(place.0 >= 0 && place.1 >= 0 && place.0 + 1180 <= 1920);
        }
    }

    #[test]
    fn steps_parse() {
        let raw = serde_json::json!(["click", "button:Save", {"near": "Total"}]);
        let step = Step::parse(&raw).unwrap();
        assert_eq!((step.op.as_str(), step.maybe(0).as_deref(), step.opt_str("near")), ("click", Some("button:Save"), Some("Total")));
        let raw = serde_json::json!("see");
        assert_eq!(Step::parse(&raw).unwrap().op, "see");
        assert!(Step::parse(&serde_json::json!(3)).is_err());
        assert!(Step::parse(&serde_json::json!([])).is_err());
    }

    #[test]
    fn titles_are_plain_text_before_they_are_patterns() {
        let find = |want: &str| titled(vec!["Plain", "(3) Chat | C++ [new]"], |t| t.to_string(), want);
        assert_eq!(find("(3) chat"), ["(3) Chat | C++ [new]"]);
        assert_eq!(find("[new]"), ["(3) Chat | C++ [new]"]);
        assert_eq!(find("^plain$"), ["Plain"]);
        assert!(find("").is_empty() && find("(").len() == 1 && find("((").is_empty());
    }

    #[test]
    fn other_content_is_told_from_a_detail() {
        let before = "Code Issues 12 stars the files of the project";
        assert!(!is_other_text(before, "Code Issues 13 stars the files of the project"));
        assert!(is_other_text(before, "Code Issues a list with labels and dates"));
    }

    #[test]
    fn values_of_fields() {
        let (one, many) = (serde_json::json!("red"), serde_json::json!(["green", 7]));
        assert_eq!(choices(&[&one, &many]), ["red", "green", "7"]);
        assert_eq!(colour("#ff8800"), Some([255, 136, 0]));
        assert!(["ff8800", "#ff88", "#gg8800", "#ff88é"].iter().all(|c| colour(c).is_none()));
    }
}
