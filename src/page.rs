//! Reading a page through Windows UI Automation, and turning it into compact text.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ops::Range;
use std::sync::Mutex;

use windows::core::{IUnknown, Interface, BSTR, GUID, HRESULT};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::*;
use windows::Win32::System::Ole::{SafeArrayDestroy, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_BSTR, VT_DISPATCH, VT_I4};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::OBJID_CLIENT;

pub type Element = IUIAutomationElement;
type R<T> = windows::core::Result<T>;

pub const ROLES: &[(i32, &str)] = &[
    (50000, "button"), (50002, "checkbox"), (50003, "combo"), (50004, "input"), (50005, "link"),
    (50007, "option"), (LIST, "list"), (50011, "menuitem"), (50013, "radio"), (50015, "slider"), (50016, "spinner"),
    (50019, "tab"), (50024, "treeitem"), (50031, "splitbutton"), (NO_KIND, "date"),
];
/// Roles that take a value, all found under the name `field`.
const FIELDS: &[&str] = &["input", "combo", "checkbox", "radio", "slider", "spinner", "date", "list"];
/// Roles that do something when they are pressed.
pub const PRESSABLE: &[&str] = &["button", "link", "menuitem", "splitbutton", "option"];
/// Firefox shows a date or time field as a plain group of small fields.
const NO_KIND: i32 = -1;
const SPINNER: i32 = 50016;
const EDIT: i32 = 50004;
pub const DATE_PART: &str = "datetime-edit-field";
const LIST: i32 = 50008;
const LIST_ITEM: i32 = 50007;
const GROUP: i32 = 50026;
const TEXT: i32 = 50020;
const IMAGE: i32 = 50006;
const LINK: i32 = 50005;
const DOCUMENT: i32 = 50030;
const TOOLTIP: i32 = 50022;

const CACHED: &[UIA_PROPERTY_ID] = &[
    UIA_NamePropertyId, UIA_ControlTypePropertyId, UIA_BoundingRectanglePropertyId, UIA_IsEnabledPropertyId,
    UIA_IsPasswordPropertyId, UIA_AutomationIdPropertyId, UIA_ValueValuePropertyId, UIA_ValueIsReadOnlyPropertyId,
    UIA_ToggleToggleStatePropertyId, UIA_ExpandCollapseExpandCollapseStatePropertyId,
    UIA_SelectionItemIsSelectedPropertyId, UIA_HeadingLevelPropertyId,
    UIA_ClassNamePropertyId, UIA_IsSelectionItemPatternAvailablePropertyId, UIA_IsInvokePatternAvailablePropertyId,
    UIA_IsSelectionPatternAvailablePropertyId, UIA_IsTextPatternAvailablePropertyId, UIA_IsKeyboardFocusablePropertyId,
    UIA_IsOffscreenPropertyId,
];

pub struct Uia {
    pub api: IUIAutomation2,
    /// Everything below an element.
    whole: IUIAutomationCacheRequest,
    /// Only what is inside the viewport, several times faster on long pages.
    on_screen: IUIAutomationCacheRequest,
    /// Boxes and tooltips that Firefox calls out of view.
    unseen: IUIAutomationCondition,
}

/// One accessible element, copied out of Firefox in a single call with the rest of the page.
pub struct Node {
    pub el: Element,
    pub kind: i32,
    pub role: Option<&'static str>,
    pub name: String,
    pub rect: RECT,
    pub visible: bool,
    pub enabled: bool,
    pub password: bool,
    /// What a field holds, or where a link leads.
    pub value: Option<String>,
    /// A field whose text is long or has controls in it: that is read like the rest of the page.
    pub spread: bool,
    pub state: Vec<&'static str>,
    pub id_hint: String,
    pub class: String,
    pub heading: i32,
    /// Inside a control whose name already says it.
    pub in_control: bool,
    pub leaf: bool,
    /// Which block of the page it belongs to, to put inline pieces on one line.
    pub block: usize,
    pub depth: usize,
}

fn condition(api: &IUIAutomation2, property: UIA_PROPERTY_ID, value: VARIANT) -> R<IUIAutomationCondition> {
    unsafe { api.CreatePropertyCondition(property, &value) }
}

impl Uia {
    pub fn new() -> R<Uia> {
        // Windows fails to load UI Automation in two threads at the same moment.
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let _alone = ONE_AT_A_TIME.lock();
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let api: IUIAutomation2 = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
            // The whole project rests on this line. By default the UI Automation client focuses an
            // element before acting on it, which pulls its window in front of the user.
            api.SetAutoSetFocus(false)?;
            api.SetConnectionTimeout(4000)?;
            api.SetTransactionTimeout(8000)?;
            let request = |filter: &IUIAutomationCondition| -> R<IUIAutomationCacheRequest> {
                let cache = api.CreateCacheRequest()?;
                for p in CACHED {
                    cache.AddProperty(*p)?;
                }
                cache.SetTreeScope(TreeScope_Subtree)?;
                cache.SetTreeFilter(filter)?;
                Ok(cache)
            };
            let whole = request(&api.RawViewCondition()?)?;
            // Firefox takes the hidden fields of code editors for out of view.
            let shows = condition(&api, UIA_IsOffscreenPropertyId, false.into())?;
            let field = condition(&api, UIA_ControlTypePropertyId, EDIT.into())?;
            let on_screen = request(&api.CreateOrCondition(&shows, &field)?)?;
            let kind = |kind: i32| condition(&api, UIA_ControlTypePropertyId, kind.into());
            let box_or_tip = api.CreateOrCondition(&kind(GROUP)?, &kind(TOOLTIP)?)?;
            let unseen = api.CreateAndCondition(&condition(&api, UIA_IsOffscreenPropertyId, true.into())?, &box_or_tip)?;
            Ok(Uia { api, whole, on_screen, unseen })
        }
    }

    /// The boxes and tooltips that lie in view although Firefox says otherwise. It leaves out what
    /// takes no pointer, and does not look again when a page changes that without moving anything,
    /// as when a dialog fades in.
    pub fn unseen(&self, page: &Element) -> Vec<Element> {
        let find = || -> R<Vec<Element>> {
            unsafe {
                let cache = self.api.CreateCacheRequest()?;
                cache.AddProperty(UIA_BoundingRectanglePropertyId)?;
                cache.SetTreeFilter(&self.api.RawViewCondition()?)?;
                Ok(list(&page.FindAllBuildCache(TreeScope_Descendants, &self.unseen, &cache)?))
            }
        };
        let Some(view) = rect_now(page) else { return Vec::new() };
        let lies_there = |el: &Element| unsafe { el.CachedBoundingRectangle() }.is_ok_and(|r| overlaps(&r, &view));
        find().unwrap_or_default().into_iter().filter(lies_there).collect()
    }

    pub fn window(&self, hwnd: HWND) -> R<Element> {
        unsafe { self.api.ElementFromHandle(hwnd) }
    }

    pub fn by_id(&self, root: &Element, id: &str) -> Option<Element> {
        let c = condition(&self.api, UIA_AutomationIdPropertyId, id.into()).ok()?;
        unsafe { root.FindFirst(TreeScope_Descendants, &c) }.ok()
    }

    /// Whether a page is the PDF viewer of Firefox.
    pub fn shows_pdf(&self, document: &Element) -> bool {
        let Ok(walker) = (unsafe { self.api.RawViewWalker() }) else { return false };
        let first = |el: &Element| unsafe { walker.GetFirstChildElement(el) }.ok();
        let outer = first(document).and_then(|body| first(&body));
        outer.is_some_and(|el| unsafe { el.CurrentAutomationId() }.is_ok_and(|id| id == "outerContainer"))
    }

    /// What holds the page of a tab: the side of Firefox itself, which can be given the focus.
    pub fn frame(&self, panel: &Element) -> Option<Element> {
        // Firefox leaves out some pages until they are opened again, but not their frame.
        let Some(document) = self.document(panel) else { return self.children(panel).into_iter().next() };
        self.parent(&document)
    }

    fn parent(&self, el: &Element) -> Option<Element> {
        unsafe { self.api.RawViewWalker().and_then(|w| w.GetParentElement(el)) }.ok()
    }

    /// What shows the text of a code editor, for the field that catches its keys.
    pub fn editor_of(&self, field: &Element) -> Option<Element> {
        let r = rect_now(field).filter(|_| kind_now(field) == EDIT)?;
        if r.right > r.left {
            return is_cursor(&r).then(|| field.clone());
        }
        let around = std::iter::successors(self.parent(field), |el| self.parent(el)).take(2);
        around.into_iter().find(|el| rect_now(el).is_some_and(|r| is_code_frame(kind_now(el), &name_now(el), &r)))
    }

    /// Whether a field of Firefox itself has its focus: the address bar, or the search bar that lies
    /// beside the `frame` of a page.
    pub fn bar_has_focus(&self, root: &Element, panel: &Element, frame: &Element) -> bool {
        let Ok(focused) = condition(&self.api, UIA_HasKeyboardFocusPropertyId, true.into()) else { return false };
        let page = identity(frame);
        let beside = self.children(panel).into_iter().filter(|c| identity(c) != page);
        let mut bars = self.by_id(root, "nav-bar").into_iter().chain(beside);
        bars.any(|bar| unsafe { bar.FindFirst(TreeScope_Descendants, &focused) }.is_ok())
    }

    /// What is directly below an element, with the bare texts that a search leaves out.
    pub fn children(&self, el: &Element) -> Vec<Element> {
        let next = |walker: &IUIAutomationTreeWalker, el: &Element| unsafe { walker.GetNextSiblingElement(el) }.ok();
        let Ok(walker) = (unsafe { self.api.RawViewWalker() }) else { return Vec::new() };
        std::iter::successors(unsafe { walker.GetFirstChildElement(el) }.ok(), |el| next(&walker, el)).collect()
    }

    pub fn of_kind(&self, root: &Element, kind: UIA_CONTROLTYPE_ID) -> Vec<Element> {
        condition(&self.api, UIA_ControlTypePropertyId, kind.0.into())
            .and_then(|c| unsafe { root.FindAll(TreeScope_Descendants, &c) })
            .map(|a| list(&a))
            .unwrap_or_default()
    }

    pub fn document(&self, panel: &Element) -> Option<Element> {
        let c = condition(&self.api, UIA_ControlTypePropertyId, UIA_DocumentControlTypeId.0.into()).ok()?;
        unsafe { panel.FindFirst(TreeScope_Descendants, &c) }.ok()
    }

    /// The panels that Firefox itself shows over a window, like the one of the downloads, by id.
    pub fn panels(&self, root: &Element) -> Vec<(String, Element)> {
        let ask = || -> R<IUIAutomationElementArray> {
            unsafe {
                let cache = self.api.CreateCacheRequest()?;
                cache.AddProperty(UIA_AutomationIdPropertyId)?;
                cache.AddProperty(UIA_BoundingRectanglePropertyId)?;
                root.FindAllBuildCache(TreeScope_Children, &self.api.RawViewCondition()?, &cache)
            }
        };
        let all = ask().map(|a| list(&a)).unwrap_or_default();
        let shows = |el: &Element| unsafe { el.CachedBoundingRectangle() }.is_ok_and(|r| r.right > r.left);
        all.into_iter().filter(shows).map(|el| (unsafe { el.CachedAutomationId() }.unwrap_or_default().to_string(), el)).collect()
    }

    /// The element on top at a point of the screen, as if no other window covered this one.
    pub fn top_at(&self, surface: &IAccessible, (x, y): (i32, i32)) -> Option<Element> {
        let hit = below(&unsafe { surface.accHitTest(x, y) }.ok()?)?;
        unsafe { self.api.ElementFromIAccessible(&hit, 0) }.ok()
    }

    /// What has the focus in a window.
    pub fn focused(&self, hwnd: HWND) -> Option<Element> {
        unsafe { self.api.ElementFromIAccessible(&focused(hwnd)?, 0) }.ok()
    }

    /// What a click at a point of the screen presses.
    pub fn control_at(&self, hwnd: HWND, at: (i32, i32)) -> Option<Element> {
        let top = self.top_at(&surface(hwnd)?, at)?;
        self.line_up(&top).into_iter().find(|e| PRESSABLE.contains(&role_now(e)))
    }

    /// An element and everything it lies in, from the inside out.
    pub fn line_up(&self, el: &Element) -> Vec<Element> {
        let walker = unsafe { self.api.RawViewWalker() }.ok();
        let above = |el: &Element| unsafe { walker.as_ref()?.GetParentElement(el) }.ok();
        std::iter::successors(Some(el.clone()), above).take(200).collect()
    }

    /// Whether an element is another one or lies in it.
    pub fn lies_in(&self, el: &Element, outer: &Element) -> bool {
        let outer = identity(outer);
        self.line_up(el).iter().any(|e| identity(e) == outer)
    }

    /// Whether an element lies in the one with an id.
    pub fn is_within(&self, el: &Element, id: &str) -> bool {
        self.line_up(el).iter().any(|e| unsafe { e.CurrentAutomationId() }.is_ok_and(|have| have == id))
    }

    /// Whether an element, or something it lies in, has this name.
    pub fn bears(&self, el: &Element, name: &str) -> bool {
        !name.is_empty() && self.line_up(el).iter().any(|e| squeeze(&name_now(e)) == name)
    }

    /// What a click on `el` meets where `top` is the element on top.
    pub fn meets(&self, el: &Element, top: &Element) -> Meets {
        let (wanted, name) = (identity(el), squeeze(&name_now(el)));
        let above = self.line_up(top);
        // The label of a field passes a click on, and so does a link around a title: both have
        // the name of what they stand for.
        let stands_for = |e: &Element| !name.is_empty() && kind_now(e) != DOCUMENT && squeeze(&name_now(e)) == name;
        if above.iter().any(|e| identity(e) == wanted || stands_for(e)) {
            return Meets::It;
        }
        let hit = identity(top);
        if self.line_up(el).iter().any(|e| identity(e) == hit) {
            return Meets::Nothing;
        }
        let named = above.iter().take_while(|e| kind_now(e) != DOCUMENT).map(name_now).find(|n| !n.trim().is_empty());
        // A search leaves out texts that stand right in the box.
        let texts = || self.children(top).into_iter().chain(self.of_kind(top, UIA_TextControlTypeId));
        let text = || texts().map(|t| name_now(&t)).find(|n| !n.trim().is_empty());
        Meets::Other(named.or_else(text).map_or("something without a name".into(), |n| quoted(&cut(&squeeze(&n), 60))))
    }

    /// Reads everything below `root`. With `fast`, only what is scrolled into view.
    pub fn read(&self, root: &Element, fast: bool) -> R<Vec<Node>> {
        let cached = unsafe { root.BuildUpdatedCache(if fast { &self.on_screen } else { &self.whole }) }?;
        let mut nodes = Vec::with_capacity(512);
        walk(&cached, Inside::Page, 0, 0, fast, &mut nodes);
        if let Some(view) = nodes.first().map(|n| n.rect) {
            for n in &mut nodes {
                n.visible = overlaps(&n.rect, &view);
            }
        }
        Ok(nodes)
    }
}

/// What a click at a point would reach, seen from the element it is meant for.
pub enum Meets {
    It,
    /// The point is beside the element, as between the lines of a link, with nothing over it.
    Nothing,
    /// Something else lies there: its name.
    Other(String),
}

/// A window through the older accessibility interface, which can tell what lies at a point.
pub fn surface(hwnd: HWND) -> Option<IAccessible> {
    let mut found = std::ptr::null_mut();
    unsafe {
        AccessibleObjectFromWindow(hwnd, OBJID_CLIENT.0 as u32, &IAccessible::IID, &mut found).ok()?;
        (!found.is_null()).then(|| IAccessible::from_raw(found))
    }
}

/// Whether an element is drawn without any see-through, by its `identity`. Only IAccessible2 tells
/// that, which the windows crate does not have.
pub fn is_solid(surface: &IAccessible, identity: &[i32]) -> Option<bool> {
    const IACCESSIBLE2: GUID = GUID::from_u128(0xE89F726E_C4F4_4C19_BB19_B647D7FA8478);
    /// The place of `get_states` in its table.
    const GET_STATES: usize = 35;
    const OPAQUE: i32 = 0x400;
    type GetStates = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;
    unsafe {
        let found = surface.get_accChild(&(*identity.last()?).into()).ok()?;
        let provider: IServiceProvider = found.cast().ok()?;
        let mut raw = std::ptr::null_mut();
        (Interface::vtable(&provider).QueryService)(provider.as_raw(), &IACCESSIBLE2, &IACCESSIBLE2, &mut raw).ok().ok()?;
        let element = (!raw.is_null()).then(|| IUnknown::from_raw(raw))?;
        let table = *element.as_raw().cast::<*const *const c_void>();
        let get_states: GetStates = std::mem::transmute(*table.add(GET_STATES));
        let mut states = 0;
        get_states(element.as_raw(), &mut states).ok().ok()?;
        Some(states & OPAQUE != 0)
    }
}

pub fn is_tooltip(el: &Element) -> bool {
    kind_now(el) == TOOLTIP
}

/// The element that the older interface answers with.
fn below(answer: &VARIANT) -> Option<IAccessible> {
    if answer.vt() != VT_DISPATCH {
        return None;
    }
    unsafe { answer.Anonymous.Anonymous.Anonymous.pdispVal.as_ref() }?.cast().ok()
}

/// What has the focus in a window.
fn focused(hwnd: HWND) -> Option<IAccessible> {
    let focus = |at: &IAccessible| below(&unsafe { at.accFocus() }.ok()?);
    std::iter::successors(surface(hwnd), focus).take(9).last()
}

pub fn password_has_focus(hwnd: HWND) -> bool {
    const STATE_PROTECTED: i32 = 0x2000_0000;
    let state = focused(hwnd).and_then(|at| unsafe { at.get_accState(&0.into()) }.ok());
    state.is_some_and(|s| i32::try_from(&s).is_ok_and(|s| s & STATE_PROTECTED != 0))
}

fn list(array: &IUIAutomationElementArray) -> Vec<Element> {
    unsafe { (0..array.Length().unwrap_or(0)).filter_map(|i| array.GetElement(i).ok()).collect() }
}

fn overlaps(r: &RECT, view: &RECT) -> bool {
    r.right > r.left && r.bottom > r.top
        && r.right.min(view.right) - r.left.max(view.left) >= 2
        && r.bottom.min(view.bottom) - r.top.max(view.top) >= 2
}

fn number(el: &Element, p: UIA_PROPERTY_ID) -> Option<i32> {
    let v = unsafe { el.GetCachedPropertyValueEx(p, true) }.ok()?;
    (v.vt() == VT_I4).then(|| i32::try_from(&v).ok()).flatten()
}

fn flag(el: &Element, p: UIA_PROPERTY_ID) -> Option<bool> {
    let v = unsafe { el.GetCachedPropertyValueEx(p, true) }.ok()?;
    (v.vt() == VT_BOOL).then(|| bool::try_from(&v).ok()).flatten()
}

fn string(el: &Element, p: UIA_PROPERTY_ID) -> Option<String> {
    let v = unsafe { el.GetCachedPropertyValueEx(p, true) }.ok()?;
    (v.vt() == VT_BSTR).then(|| BSTR::try_from(&v).ok()).flatten().map(|b| b.to_string())
}

/// What an element lies in.
#[derive(Clone, Copy, PartialEq)]
enum Inside {
    Page,
    /// The text of a field, which can have controls of its own.
    Field,
    /// A control whose name already says it.
    Control,
}

/// Code editors draw their text themselves, and many catch the keys in a field as thin as the
/// cursor. A field of a single pixel is hidden from everybody.
fn is_cursor(field: &RECT) -> bool {
    let (width, height) = (field.right - field.left, field.bottom - field.top);
    (1..=12).contains(&width) && width.max(height) > 2
}

/// Others catch them in a field without a size, one or two levels below a frame for code: Firefox
/// shows that as a text without a name.
fn is_code_frame(kind: i32, name: &str, r: &RECT) -> bool {
    kind == TEXT && name.is_empty() && r.right > r.left
}

/// Whether an element is a box for rich text, without a role that says so: a group that tells its
/// text and takes the keyboard, or a page inside the page that can be typed into.
fn is_editor(el: &Element, kind: i32) -> bool {
    let is = |p| flag(el, p) == Some(true);
    let takes_a_value = matches!(kind, GROUP | DOCUMENT) && flag(el, UIA_ValueIsReadOnlyPropertyId) == Some(false);
    takes_a_value || kind == GROUP && is(UIA_IsTextPatternAvailablePropertyId) && is(UIA_IsKeyboardFocusablePropertyId)
}

fn walk(el: &Element, lies: Inside, block: usize, depth: usize, fast: bool, into: &mut Vec<Node>) {
    let at = into.len();
    let in_control = lies == Inside::Control;
    let node = unsafe {
        let kind = el.CachedControlType().map(|k| k.0).unwrap_or(0);
        let mut rect = el.CachedBoundingRectangle().unwrap_or_default();
        let above = |up| into.iter().rev().find(|n| n.depth + up == depth);
        let editor = match rect {
            _ if kind != EDIT => None,
            // A little room around it, or it is too small to count as in view.
            r if is_cursor(&r) => Some(RECT { left: r.left - 2, top: r.top - 2, right: r.right + 2, bottom: r.bottom + 2 }),
            r if r.right > r.left => None,
            _ => [1, 2].into_iter().filter_map(above).find(|n| is_code_frame(n.kind, &n.name, &n.rect)).map(|n| n.rect),
        };
        if fast && editor.is_none() && kind == EDIT && flag(el, UIA_IsOffscreenPropertyId) == Some(true) {
            return;
        }
        let mut role = ROLES.iter().find(|r| r.0 == kind).map(|r| r.1);
        if is_editor(el, kind) {
            role = Some("input");
        }
        // Lists of text are no controls, and the list of a combo is part of it.
        if kind == LIST && (in_control || flag(el, UIA_IsSelectionPatternAvailablePropertyId) != Some(true)) {
            role = None;
        }
        let mut state = Vec::new();
        let mut value = None;
        let password = el.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(false);
        let enabled = el.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
        if role.is_some() {
            if !enabled {
                state.push("disabled");
            }
            match number(el, UIA_ToggleToggleStatePropertyId) {
                // Nothing else tells a switch from other buttons.
                Some(0) if role == Some("button") => state.push("off"),
                Some(1) => state.push("on"),
                Some(2) => state.push("mixed"),
                _ => {}
            }
            if flag(el, UIA_SelectionItemIsSelectedPropertyId) == Some(true) {
                state.push("selected");
            }
            match number(el, UIA_ExpandCollapseExpandCollapseStatePropertyId) {
                Some(0) => state.push("closed"),
                Some(1) => state.push("open"),
                _ => {}
            }
            if matches!(role, Some("input" | "combo" | "slider" | "spinner" | "link")) && !password {
                value = string(el, UIA_ValueValuePropertyId).filter(|v| !v.is_empty());
            }
        }
        if let Some(place) = editor {
            (rect, state) = (place, vec!["code editor"]);
        }
        Node {
            el: el.clone(),
            kind,
            role,
            name: squeeze(&el.CachedName().map(|n| n.to_string()).unwrap_or_default()),
            rect,
            visible: false,
            enabled,
            password,
            value,
            state,
            spread: false,
            id_hint: el.CachedAutomationId().map(|n| n.to_string()).unwrap_or_default(),
            class: el.CachedClassName().map(|n| n.to_string()).unwrap_or_default(),
            heading: number(el, UIA_HeadingLevelPropertyId).map_or(0, |h| if (80051..=80059).contains(&h) { h - 80050 } else { 0 }),
            in_control,
            leaf: true,
            block,
            depth,
        }
    };
    let inside = match node.role {
        _ if in_control => Inside::Control,
        Some("input") => Inside::Field,
        Some(_) if !matches!(node.kind, LIST | LIST_ITEM) => Inside::Control,
        _ => lies,
    };
    // Text, links and small wrappers flow along a line. Anything else starts a block of its own.
    let inner_block = if matches!(node.kind, TEXT | LINK) && node.heading == 0 { block } else { at };
    let kind = node.kind;
    into.push(node);
    if depth > 200 {
        return;
    }
    let children = unsafe { el.GetCachedChildren() }.map(|a| list(&a)).unwrap_or_default();
    for child in &children {
        walk(child, inside, inner_block, depth + 1, fast, into);
    }
    into[at].leaf = into.len() == at + 1;
    // A list item is a control only when it can be picked and holds no control itself. In a field,
    // Firefox says of every element that it can be pressed.
    if kind == LIST_ITEM {
        let picks = [UIA_IsSelectionItemPatternAvailablePropertyId, UIA_IsInvokePatternAvailablePropertyId];
        if lies != Inside::Field && picks.iter().any(|p| flag(el, *p) == Some(true)) && into[at + 1..].iter().all(|n| n.role.is_none()) {
            into[at + 1..].iter_mut().for_each(|n| n.in_control = true);
        } else {
            into[at].role = None;
        }
    }
    // A date field is one control, not one for the day, one for the month and so on.
    let is_part = |n: &Node| n.depth == depth + 1 && n.kind == SPINNER && n.class.contains(DATE_PART);
    if kind == GROUP && into[at + 1..].iter().any(is_part) {
        let shown = into[at + 1..].iter().filter_map(|n| match n.kind {
            TEXT if n.leaf => Some(n.name.clone()),
            // AM or PM
            EDIT => n.value.as_ref().map(|v| format!(" {v}")),
            _ => None,
        });
        into[at].value = Some(shown.collect());
        into[at].role = Some("date");
        for part in &mut into[at + 1..] {
            (part.role, part.in_control) = (None, true);
        }
    }
    if into[at].role == Some("input") {
        take_in(&mut into[at..]);
    }
}

/// Gives a field, the first of these nodes, the text that lies in it.
fn take_in(nodes: &mut [Node]) {
    let Some((field, inner)) = nodes.split_first_mut() else { return };
    // A page to type into is one field with its body.
    if field.kind == DOCUMENT {
        match inner.iter_mut().find(|n| n.depth == field.depth + 1 && n.role == Some("input")) {
            Some(body) if body.kind == GROUP && body.name.is_empty() => body.role = None,
            Some(_) => {
                field.role = None;
                return;
            }
            None => {}
        }
    }
    // Firefox runs the paragraphs of a rich text together in its value.
    if field.kind != EDIT || inner.iter().any(|n| !n.leaf) {
        let text = text_of(inner);
        field.spread = text.chars().count() > SHOWN || inner.iter().any(|n| n.role.is_some());
        field.value = Some(text).filter(|t| !t.is_empty());
    }
    if !field.spread {
        inner.iter_mut().for_each(|n| n.in_control = true);
    }
}

/// How much of the text in a field is shown with it.
const SHOWN: usize = 200;

/// The texts of these nodes, with a new line where they do not share a row.
fn text_of(nodes: &[Node]) -> String {
    let mut text = String::new();
    let mut last: Option<RECT> = None;
    for n in nodes.iter().filter(|n| n.leaf && matches!(n.kind, TEXT | IMAGE) && n.rect.right > n.rect.left) {
        if last.is_some_and(|r| !share_a_row(&r, &n.rect)) {
            text.push('\n');
        }
        text.push_str(&unsafe { n.el.CachedName() }.map(|n| n.to_string()).unwrap_or_default());
        last = Some(n.rect);
    }
    text.trim().to_string()
}

fn share_a_row(a: &RECT, b: &RECT) -> bool {
    let shared = a.bottom.min(b.bottom) - a.top.max(b.top);
    shared * 2 >= (a.bottom - a.top).min(b.bottom - b.top).max(1)
}

/// Marks for direction, line breaks and the look of emoji, which nobody sees or would write.
fn is_unseen(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{fe0f}' | '\u{feff}')
}

/// A text between quotes, on one line.
pub fn quoted(text: &str) -> String {
    let mut out = String::from('"');
    for c in text.chars().filter(|c| !is_unseen(*c)) {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\u{a0}' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A text without what cannot be seen in it, and with single spaces only.
pub fn squeeze(text: &str) -> String {
    if text.contains(is_unseen) {
        return squeeze(&text.replace(is_unseen, ""));
    }
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

pub fn cut(text: &str, chars: usize) -> String {
    match text.char_indices().nth(chars) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_string(),
    }
}

pub fn same_rect(a: &RECT, b: &RECT) -> bool {
    (a.left, a.top, a.right, a.bottom) == (b.left, b.top, b.right, b.bottom)
}

/// The identity Firefox gives an element for as long as it exists.
pub fn identity(el: &Element) -> Vec<i32> {
    unsafe {
        let Ok(array) = el.GetRuntimeId() else { return Vec::new() };
        if array.is_null() {
            return Vec::new();
        }
        let (low, high) = (SafeArrayGetLBound(array, 1).unwrap_or(0), SafeArrayGetUBound(array, 1).unwrap_or(-1));
        let ids = (low..=high)
            .map(|i| {
                let mut v = 0i32;
                let _ = SafeArrayGetElement(array, &i, (&mut v as *mut i32).cast());
                v
            })
            .collect();
        let _ = SafeArrayDestroy(array);
        ids
    }
}

pub fn pattern<T: Interface>(el: &Element, id: UIA_PATTERN_ID) -> Option<T> {
    unsafe { el.GetCurrentPatternAs::<T>(id) }.ok()
}

pub fn rect_now(el: &Element) -> Option<RECT> {
    unsafe { el.CurrentBoundingRectangle() }.ok()
}

/// Whether an element was taken off the page, or takes no place on it any more.
pub fn is_gone(el: &Element) -> bool {
    rect_now(el).is_none_or(|r| r.right <= r.left)
}

pub fn value_now(el: &Element) -> Option<String> {
    let v: IUIAutomationValuePattern = pattern(el, UIA_ValuePatternId)?;
    unsafe { v.CurrentValue() }.ok().map(|b| b.to_string())
}

/// Whether this is a whole page, as in a frame.
pub fn is_page(el: &Element) -> bool {
    kind_now(el) == DOCUMENT
}

/// What a field holds.
pub fn held(el: &Element) -> Option<String> {
    // The value of a page that can be typed into is its address.
    let value = if is_page(el) { None } else { value_now(el) };
    // Firefox puts this sign where a text is empty.
    value.or_else(|| text_now(el, 2_000_000)).map(|text| text.replace('\u{fffc}', ""))
}

/// Puts a text into a field that takes one without keys. Returns whether Firefox accepted it.
pub fn set_value(el: &Element, text: &str) -> bool {
    let value: Option<IUIAutomationValuePattern> = pattern(el, UIA_ValuePatternId);
    !is_page(el) && value.is_some_and(|v| unsafe { v.SetValue(&text.into()) }.is_ok())
}

pub fn name_now(el: &Element) -> String {
    unsafe { el.CurrentName() }.map(|b| b.to_string()).unwrap_or_default()
}

fn kind_now(el: &Element) -> i32 {
    unsafe { el.CurrentControlType() }.map_or(0, |k| k.0)
}

pub fn role_now(el: &Element) -> &'static str {
    let kind = kind_now(el);
    ROLES.iter().find(|r| r.0 == kind).map_or("text", |r| r.1)
}

pub fn class_now(el: &Element) -> String {
    unsafe { el.CurrentClassName() }.map(|b| b.to_string()).unwrap_or_default()
}

/// Moves the focus inside Firefox to an element. `SetFocus` of UI Automation would first bring the
/// window to the front.
pub fn take_focus(el: &Element) -> R<()> {
    unsafe {
        let old: IUIAutomationLegacyIAccessiblePattern = el.GetCurrentPatternAs(UIA_LegacyIAccessiblePatternId)?;
        old.Select(SELFLAG_TAKEFOCUS as i32)
    }
}

/// Whether this is a switch, or another button that stays down.
pub fn toggles(el: &Element) -> bool {
    pattern::<IUIAutomationTogglePattern>(el, UIA_TogglePatternId).is_some()
}

/// Whether this opens something that is closed now, and is no field to write into.
pub fn is_closed(el: &Element) -> bool {
    let opens = pattern::<IUIAutomationExpandCollapsePattern>(el, UIA_ExpandCollapsePatternId);
    let writes = || pattern::<IUIAutomationValuePattern>(el, UIA_ValuePatternId).is_some_and(|v| unsafe { v.CurrentIsReadOnly() }.is_ok_and(|b| !b.as_bool()));
    opens.is_some_and(|p| unsafe { p.CurrentExpandCollapseState() }.is_ok_and(|s| s == ExpandCollapseState_Collapsed)) && !writes()
}

/// Whether a checkbox is ticked, a switch is on or a radio button is picked.
pub fn is_on(el: &Element) -> bool {
    let ticked = pattern::<IUIAutomationTogglePattern>(el, UIA_TogglePatternId)
        .is_some_and(|p| unsafe { p.CurrentToggleState() }.is_ok_and(|s| s == ToggleState_On));
    ticked
        || pattern::<IUIAutomationSelectionItemPattern>(el, UIA_SelectionItemPatternId)
            .is_some_and(|p| unsafe { p.CurrentIsSelected() }.is_ok_and(|b| b.as_bool()))
}

/// The text of a whole page in one call: a few milliseconds even for a very long one.
pub fn text_now(document: &Element, chars: i32) -> Option<String> {
    let t: IUIAutomationTextPattern = pattern(document, UIA_TextPatternId)?;
    unsafe { t.DocumentRange().and_then(|r| r.GetText(chars)) }.ok().map(|b| b.to_string())
}

/// The text that a page shows inside one of its elements, without names meant for screen readers.
pub fn text_within(document: &Element, el: &Element) -> Option<String> {
    let t: IUIAutomationTextPattern = pattern(document, UIA_TextPatternId)?;
    unsafe { t.RangeFromChild(el).and_then(|r| r.GetText(1000)) }.ok().map(|b| b.to_string())
}

/// Presses, picks or opens an element without the mouse. Returns what was done.
pub fn activate(el: &Element) -> Option<&'static str> {
    unsafe {
        if let Some(p) = pattern::<IUIAutomationInvokePattern>(el, UIA_InvokePatternId) {
            return p.Invoke().ok().map(|_| "pressed");
        }
        if let Some(p) = pattern::<IUIAutomationSelectionItemPattern>(el, UIA_SelectionItemPatternId) {
            return p.Select().ok().map(|_| "selected");
        }
        if let Some(p) = pattern::<IUIAutomationTogglePattern>(el, UIA_TogglePatternId) {
            return p.Toggle().ok().map(|_| "toggled");
        }
        if let Some(p) = pattern::<IUIAutomationExpandCollapsePattern>(el, UIA_ExpandCollapsePatternId) {
            return p.Expand().ok().map(|_| "opened");
        }
    }
    None
}

// ---------------------------------------------------------------- numbers that stay the same

/// Gives every control a short number. The same element keeps its number for as long as it
/// lives, whatever else changes on the page.
#[derive(Default)]
pub struct Refs {
    numbers: HashMap<Vec<i32>, u32>,
    /// The elements by number, each with its role, its name and the last call that read it.
    pub known: HashMap<u32, (Element, &'static str, String, u32)>,
    next: u32,
    call: u32,
}

impl Refs {
    /// Starts a call. Forgets what was last read long ago when there is too much, as each element
    /// takes some kilobytes. Numbers go on, so an old one can never mean something new.
    pub fn next_call(&mut self) {
        self.call += 1;
        for age in [20, 5, 1] {
            if self.known.len() > 5000 {
                self.known.retain(|_, known| known.3 + age >= self.call);
                self.numbers.retain(|_, number| self.known.contains_key(number));
            }
        }
    }

    pub fn number(&mut self, n: &Node) -> u32 {
        let id = identity(&n.el);
        let number = *self.numbers.entry(id).or_insert_with(|| {
            self.next += 1;
            self.next
        });
        self.known.insert(number, (n.el.clone(), n.role.unwrap_or("text"), n.name.clone(), self.call));
        number
    }
}

// ---------------------------------------------------------------- page to text

/// The page as lines of text, each line a list of pieces. Pieces that sit on one row share a
/// line, which keeps menus, tables and sentences readable and short. With `plain`, controls
/// are written as their names only, for reading and not for acting.
pub fn render(nodes: &[Node], refs: &mut Refs, everything: bool, plain: bool, scale: f32) -> Vec<Vec<String>> {
    let mut lines: Vec<Vec<String>> = Vec::new();
    let mut prev: Option<(&Node, String)> = None;
    let mut width = 0;
    let row = 40.0 * scale;
    // A text that only says the name of the control beside it, like the label of a field.
    let names = |text: &Node, control: &Node| {
        let is_label = text.role.is_none() && text.kind != IMAGE && text.heading == 0;
        !plain && is_label && control.role.is_some() && !control.spread && text.name == control.name
    };
    for n in nodes {
        if !(n.visible || everything) || (n.rect.right <= n.rect.left && n.role.is_none()) {
            continue;
        }
        let piece = if let Some(role) = n.role.filter(|_| !plain) {
            if n.in_control && n.name.is_empty() {
                continue;
            }
            let mut s = format!("[{}] {role}", refs.number(n));
            if !n.name.is_empty() {
                s.push_str(&format!(" {}", quoted(&cut(&n.name, 160))));
            } else if !n.id_hint.is_empty() {
                s.push_str(&format!(" #{}", cut(&n.id_hint, 40)));
            }
            let mut notes: Vec<String> = n.state.iter().map(|s| s.to_string()).collect();
            if n.password {
                notes.push("password".into());
            } else if n.spread {
                notes.push("its text follows".into());
            } else if let Some(v) = n.value.as_ref().filter(|v| role != "link" && squeeze(v) != n.name) {
                notes.push(format!("value={}", quoted(&cut(v, SHOWN))));
            }
            if !notes.is_empty() {
                s.push_str(&format!(" ({})", notes.join(", ")));
            }
            s
        } else if n.role.is_some() {
            match n.value.as_ref().filter(|_| !n.password && !n.spread && n.role != Some("link")) {
                _ if n.in_control => continue,
                Some(v) if n.name.is_empty() => cut(v, 5000),
                Some(v) => format!("{}: {}", cut(&n.name, 160), cut(v, 5000)),
                None if n.name.is_empty() => continue,
                None => cut(&n.name, 300),
            }
        } else if n.in_control || n.name.is_empty() {
            continue;
        } else if matches!(n.kind, TEXT | GROUP) && n.leaf {
            cut(&n.name, 2000)
        } else if n.kind == IMAGE && n.leaf {
            format!("(image {})", quoted(&cut(&n.name, 100)))
        } else {
            continue;
        };
        let mut joins = prev.as_ref().is_some_and(|(last, said)| {
            let r = &last.rect;
            let (a, b) = (r.bottom - r.top, n.rect.bottom - n.rect.top);
            // Controls of one height, like the days of a calendar, make a row even when they are tall.
            let alike = (a - b).abs() <= 2 && number_of(said).is_some() && number_of(&piece).is_some();
            let is_flat = (a.max(b) as f32) < if alike { row * 2.0 } else { row };
            share_a_row(r, &n.rect) && (last.block == n.block || is_flat && n.rect.left >= r.right - 4)
        });
        // A label is often read twice, once as text and once as the name of its control. Equal
        // neighbours of one kind, like a row of avatars, are different things.
        if prev.as_ref().is_some_and(|(last, said)| *said == piece && last.kind != n.kind || names(n, last)) {
            continue;
        }
        // A label that came first gives way to its control.
        if let Some(line) = lines.last_mut().filter(|_| prev.as_ref().is_some_and(|(last, _)| names(last, n))) {
            line.pop();
            if line.is_empty() {
                lines.pop();
                joins = false;
            }
        }
        let heading = if n.heading > 0 { format!("{} {piece}", "#".repeat(n.heading as usize)) } else { piece.clone() };
        match lines.last_mut() {
            Some(line) if joins && width < 600 => {
                width += piece.len() + 1;
                line.push(piece.clone());
            }
            _ => {
                width = heading.len();
                lines.push(vec![heading]);
            }
        }
        prev = Some((n, piece));
    }
    lines
}

pub fn joined(lines: &[Vec<String>]) -> Vec<String> {
    lines.iter().map(|l| l.join(" ")).collect()
}

/// The number at the start of a piece like `[12] button "Save"`.
fn number_of(piece: &str) -> Option<&str> {
    piece.strip_prefix('[')?.split_once(']').map(|p| p.0)
}

/// A piece of a reading, with the number of its line there.
pub type Piece = (usize, String);

/// What changed between two readings, piece by piece: what is new, what changed in place (a
/// box ticked, a value typed) and what went away. Numbers are stable, so an equal piece really
/// is the same thing.
pub fn changes(before: &[Vec<String>], after: &[Vec<String>]) -> (Vec<Piece>, Vec<Piece>, Vec<Piece>) {
    let (added, removed) = (lacking(after, before), lacking(before, after));
    let numbers = |pieces: &[Piece]| pieces.iter().filter_map(|p| number_of(&p.1)).map(String::from).collect::<HashSet<_>>();
    let (old, new) = (numbers(&removed), numbers(&added));
    let is = |p: &Piece, set: &HashSet<String>| number_of(&p.1).is_some_and(|n| set.contains(n));
    let (changed, added) = added.into_iter().partition(|p| is(p, &old));
    (added, changed, removed.into_iter().filter(|p| !is(p, &new)).collect())
}

/// The pieces of a reading that another one lacks. Equal pieces are counted.
fn lacking(lines: &[Vec<String>], other: &[Vec<String>]) -> Vec<Piece> {
    let mut there: HashMap<&str, i32> = HashMap::new();
    for piece in other.iter().flatten() {
        *there.entry(piece).or_default() += 1;
    }
    let mut lacking = Vec::new();
    for (line, piece) in lines.iter().enumerate().flat_map(|(i, line)| line.iter().map(move |piece| (i, piece))) {
        match there.get_mut(piece.as_str()) {
            Some(n) if *n > 0 => *n -= 1,
            _ => lacking.push((line, piece.clone())),
        }
    }
    lacking
}

/// Pieces as lines of text: those that shared a line share one again. Half or more of a line of
/// `whole` brings all of it, as a piece that other lines have too is not among the changes.
pub fn rows(pieces: &[Piece], whole: &[Vec<String>]) -> Vec<String> {
    let row = |row: &[Piece]| match whole.get(row[0].0).filter(|line| row.len() * 2 >= line.len()) {
        Some(line) => line.join(" "),
        None => row.iter().map(|p| p.1.as_str()).collect::<Vec<_>>().join(" "),
    };
    pieces.chunk_by(|a, b| a.0 == b.0).map(row).collect()
}

// ---------------------------------------------------------------- finding by name

/// What a step points at: `button:Save`, `text:Total`, a plain name, or a number from `see`.
#[derive(Debug, PartialEq)]
pub enum Target {
    Number(u32),
    Named { role: Option<String>, name: String },
}

impl Target {
    pub fn parse(text: &str) -> Target {
        let bare = text.trim().trim_start_matches('[').trim_end_matches(']');
        if let Ok(n) = bare.parse() {
            return Target::Number(n);
        }
        if let Some((role, name)) = text.split_once(':') {
            if role == "text" || role == "field" || ROLES.iter().any(|r| r.1 == role) {
                return Target::Named { role: Some(role.into()), name: squeeze(name) };
            }
        }
        Target::Named { role: None, name: squeeze(text) }
    }
}

/// The role that a target like `slider` is the plain word for.
pub fn role_in(name: &str) -> Option<&'static str> {
    let word = name.to_lowercase();
    ROLES.iter().map(|r| r.1).chain(["field"]).find(|r| *r == word)
}

/// Whether a match is a sentence with the wanted name somewhere in it, not something called that.
pub fn only_mentions(n: &Node, name: &str) -> bool {
    n.role.is_none() && is_long_for(&n.name, name) && fit(n, name) == 1
}

fn is_long_for(text: &str, name: &str) -> bool {
    let long = text.chars().count();
    long > 40 && long > 3 * name.chars().count()
}

/// 0 is no match, higher is better.
fn score(name: &str, want: &str) -> u8 {
    if want.is_empty() {
        return 1;
    }
    if name == want {
        return 4;
    }
    let (name, want) = (name.to_lowercase(), want.to_lowercase());
    if name == want { 3 } else if name.starts_with(&want) { 2 } else if name.contains(&want) { 1 } else { 0 }
}

/// How well an element fits a name. It also answers to its id, written `#id`, and a field without
/// a name to the text in it.
fn fit(n: &Node, want: &str) -> u8 {
    let has_id = want.strip_prefix('#').is_some_and(|id| !id.is_empty() && id == n.id_hint);
    let text = n.value.as_ref().filter(|_| n.name.is_empty() && matches!(n.role, Some("input" | "combo")));
    match text.filter(|_| !want.is_empty()) {
        _ if has_id => 4,
        Some(text) => score(&squeeze(text), want),
        None => score(&n.name, want),
    }
}

fn fits(role: &str, want: Option<&str>) -> bool {
    want.is_none_or(|w| match w {
        "field" => is_field(role),
        WRITABLE => is_field(role) && !matches!(role, "checkbox" | "radio"),
        CHOICES => matches!(role, "combo" | "list"),
        w => w == role,
    })
}

/// Stands for every role that takes a text or a number.
pub const WRITABLE: &str = "writable";
/// Stands for every role that offers choices.
pub const CHOICES: &str = "choices";

pub fn is_field(role: &str) -> bool {
    FIELDS.contains(&role)
}

fn middle(r: &RECT) -> (i32, i32) {
    ((r.left + r.right) / 2, (r.top + r.bottom) / 2)
}

/// The smallest part of a page around the node `at` that holds a wanted one: a row, a card, a
/// section. `depths` lists how deep each node of the page lies.
fn part_around(depths: &[usize], at: usize, wanted: &[usize]) -> Option<Range<usize>> {
    let mut from = at;
    loop {
        let to = (from + 1..depths.len()).find(|&i| depths[i] <= depths[from]).unwrap_or(depths.len());
        if wanted.iter().any(|i| (from..to).contains(i)) {
            return Some(from..to);
        }
        from = (0..from).rev().find(|&i| depths[i] < depths[from])?;
    }
}

/// The best match and how many were equally good.
pub fn find<'a>(nodes: &'a [Node], role: Option<&str>, name: &str, near: Option<&str>) -> Option<(&'a Node, usize)> {
    let pick = |controls: bool| -> Vec<(usize, u8)> {
        let named = |n: &Node| !(n.name.is_empty() && name.is_empty()) && n.kind != DOCUMENT;
        let meant = |n: &Node| if controls { n.role.is_some_and(|have| fits(have, role)) } else { named(n) };
        nodes.iter().enumerate().filter(|(_, n)| meant(n)).map(|(i, n)| (i, fit(n, name))).filter(|m| m.1 > 0).collect()
    };
    let mut found = if role == Some("text") { Vec::new() } else { pick(true) };
    if found.is_empty() && (role.is_none() || role == Some("text")) {
        found = pick(false);
        // The innermost element of a text is the one to aim at.
        let smallest = |n: &Node| (n.rect.right - n.rect.left) as i64 * (n.rect.bottom - n.rect.top) as i64;
        found.sort_by_key(|(i, _)| smallest(&nodes[*i]));
    }
    // What can be seen and used wins over an equal match that cannot.
    let rank = |i: usize, s: u8| (s, nodes[i].visible, nodes[i].enabled);
    let best = found.iter().map(|(i, s)| rank(*i, *s)).max()?;
    let Some(near) = near else {
        let found: Vec<usize> = found.into_iter().filter(|(i, s)| rank(*i, *s) == best).map(|m| m.0).collect();
        return Some((&nodes[*found.first()?], found.len()));
    };
    // The same name in other letters counts too: rows often write it differently than a menu does.
    let good: HashMap<usize, u8> = found.into_iter().filter(|(_, s)| *s >= best.0.min(3)).collect();
    let found: Vec<usize> = good.keys().copied().collect();
    let top = nodes.iter().map(|n| score(&n.name, near)).max().filter(|s| *s > 0)?;
    let depths: Vec<usize> = nodes.iter().map(|n| n.depth).collect();
    let distance = |text: usize, other: usize| {
        let (from, to) = (middle(&nodes[text].rect), middle(&nodes[other].rect));
        // The same row counts for more than the same column, and below a text for more than above
        // it, as with a heading.
        let down = to.1 - from.1;
        (to.0 - from.0).abs() + if down < 0 { -6 * down } else { 3 * down }
    };
    let texts = (0..nodes.len()).filter(|&i| nodes[i].kind != DOCUMENT && score(&nodes[i].name, near) == top);
    let close = texts.filter_map(|text| {
        let part = part_around(&depths, text, &found)?;
        good.iter().filter(|(i, _)| part.contains(i)).map(|(&i, s)| (part.len(), 4 - s, distance(text, i), i)).min()
    });
    close.min().map(|(.., i)| (&nodes[i], 1))
}

/// Names on the page that resemble a missing one, to correct a wrong guess in one go.
pub fn similar(nodes: &[Node], role: Option<&str>, name: &str) -> Vec<String> {
    let words: Vec<String> = name.to_lowercase().split_whitespace().filter(|w| w.len() > 2).map(String::from).collect();
    let mut out: Vec<(usize, String)> = nodes
        .iter()
        .filter(|n| n.role.is_some() && !n.name.is_empty())
        .filter_map(|n| {
            let lower = n.name.to_lowercase();
            let shared = words.iter().filter(|w| lower.contains(w.as_str())).count() * 2;
            let same_role = usize::from(role.is_some() && n.role.is_some_and(|have| fits(have, role)));
            (shared + same_role > 0).then(|| (shared + same_role, format!("{}:{}", n.role.unwrap_or(""), cut(&n.name, 60))))
        })
        .collect();
    out.sort_by_key(|m| std::cmp::Reverse(m.0));
    out.dedup();
    out.into_iter().take(6).map(|m| m.1).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets() {
        assert_eq!(Target::parse("12"), Target::Number(12));
        assert_eq!(Target::parse("[12]"), Target::Number(12));
        assert_eq!(Target::parse("button: Save  all"), Target::Named { role: Some("button".into()), name: "Save all".into() });
        assert_eq!(Target::parse("Note: read me"), Target::Named { role: None, name: "Note: read me".into() });
    }

    #[test]
    fn scores() {
        assert!(score("save", "save") > score("Save", "save"));
        assert!(score("Save", "save") > score("Save as", "save"));
        assert!(score("Save as", "save") > score("Do not save", "save"));
        assert_eq!(score("Open", "save"), 0);
    }

    #[test]
    fn plain_words_for_controls() {
        assert_eq!((role_in("Slider"), role_in("field"), role_in("sliders")), (Some("slider"), Some("field"), None));
    }

    #[test]
    fn sentences_are_long_for_a_name() {
        assert!(is_long_for("If you do not close this page, nothing happens to it", "close"));
        assert!(!is_long_for("Close this page", "close"));
        assert!(!is_long_for("If you do not close this page, nothing happens to it", "close this page, nothing"));
    }

    #[test]
    fn near_means_the_same_part_of_the_page() {
        // A page with two rows of a title and a button, then a panel with a title.
        let depths = [0, 1, 2, 3, 3, 2, 3, 3, 1, 2];
        let buttons = [4, 7];
        assert_eq!(part_around(&depths, 3, &buttons), Some(2..5));
        assert_eq!(part_around(&depths, 6, &buttons), Some(5..8));
        assert_eq!(part_around(&depths, 9, &buttons), Some(0..10));
        assert_eq!(part_around(&depths, 3, &[]), None);
    }

    #[test]
    fn differences_count_repeats() {
        let v = |s: &[&str]| vec![s.iter().map(|s| s.to_string()).collect::<Vec<_>>()];
        let (before, after) = (v(&["a", "b", "b"]), v(&["b", "a", "c"]));
        assert_eq!(rows(&lacking(&after, &before), &[]), ["c"]);
        assert_eq!(rows(&lacking(&before, &after), &[]), ["b"]);
    }

    #[test]
    fn changes_tell_new_from_changed() {
        let v = |s: &[&[&str]]| s.iter().map(|l| l.iter().map(|p| p.to_string()).collect()).collect::<Vec<Vec<String>>>();
        let before = v(&[&["Title"], &["[1] checkbox \"Terms\"", "[2] button \"Go\""], &["old", "text"], &["Sum:", "10"], &["a", "b", "c"]]);
        let after = v(&[&["Title"], &["[1] checkbox \"Terms\" (on)", "[2] button \"Go\""], &["[3] link \"More\"", "or"], &["Sum:", "12"], &["a", "b", "c", "d"]]);
        let (new, changed, gone) = changes(&before, &after);
        assert_eq!(new.len(), 4);
        assert_eq!(rows(&new, &[]), ["[3] link \"More\" or", "12", "d"]);
        assert_eq!(rows(&new, &after), ["[3] link \"More\" or", "Sum: 12", "d"]);
        assert_eq!(rows(&changed, &[]), ["[1] checkbox \"Terms\" (on)"]);
        assert_eq!(rows(&gone, &[]), ["old text", "10"]);
    }

    #[test]
    fn texts_show_as_a_person_sees_them() {
        assert_eq!(squeeze(" \u{200f}فيروز\u{200e}  🛠\u{fe0f}\u{a0}tools\n"), "فيروز 🛠 tools");
        assert_eq!(quoted("a \"b\"\n\u{a0}c\u{200b}\\"), r#""a \"b\"\n c\\""#);
    }

    #[test]
    fn cutting_respects_characters() {
        assert_eq!(cut("héllo", 2), "hé…");
        assert_eq!(cut("hé", 2), "hé");
    }
}
