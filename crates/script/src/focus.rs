//! Focus as scripts see and move it (HTML §6.6): `focus()` and `blur()`
//! on HTML, SVG and MathML elements, `document.activeElement` and
//! `document.hasFocus()`. The tab owns focus; it tells the host where it
//! is before a task (`ScriptHost::set_focus_state`) and adopts what the
//! task left (`ScriptHost::take_focus_change`). A script's change happens
//! at once, with its events, inside the call.

use std::cell::RefCell;
use std::rc::Rc;

use boa_engine::object::FunctionObjectBuilder;
use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsArgs, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, js_string};
use browser_dom::{Document, NodeId};
use browser_style::ElementStates;

use crate::dom::{dom, illegal_invocation, node_id_of};
use crate::events::{EventTargetRef, UiClass, UiEventInit};

const SVG: &str = "http://www.w3.org/2000/svg";
const MATHML: &str = "http://www.w3.org/1998/Math/MathML";

pub(crate) struct FocusState {
    /// The focused element.
    current: Option<NodeId>,
    /// A script moved focus since the tab last asked.
    changed: bool,
    /// The focused text control was edited by the user since it got
    /// focus: `change` is due when it loses it.
    edited: bool,
    /// The last script focus asked for the element to be scrolled to.
    scroll: bool,
    /// The tab's window has the system focus.
    window: bool,
}

impl Default for FocusState {
    fn default() -> Self {
        Self { current: None, changed: false, edited: false, scroll: false, window: true }
    }
}

pub(crate) type SharedFocus = Rc<RefCell<FocusState>>;

/// What a task did to focus, for the tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusChange {
    pub target: Option<NodeId>,
    /// Scroll the target into view (`focus()` without `preventScroll`).
    pub scroll: bool,
}

pub(crate) fn set_state(context: &Context, focus: Option<NodeId>, edited: bool, window: bool) {
    let Some(shared) = context.get_data::<SharedFocus>() else { return };
    let mut state = shared.borrow_mut();
    state.current = focus;
    state.edited = edited;
    state.window = window;
}

pub(crate) fn take_change(context: &Context) -> Option<FocusChange> {
    let shared = context.get_data::<SharedFocus>()?;
    let mut state = shared.borrow_mut();
    if !std::mem::take(&mut state.changed) {
        return None;
    }
    Some(FocusChange { target: state.current, scroll: std::mem::take(&mut state.scroll) })
}

fn focus_state(context: &mut Context) -> JsResult<SharedFocus> {
    context
        .get_data::<SharedFocus>()
        .cloned()
        .ok_or_else(|| JsNativeError::error().with_message("no focus state").into())
}

fn live(doc: &Document, id: NodeId) -> bool {
    doc.contains(id) && doc.is_connected(id)
}

fn has_tabindex(doc: &Document, id: NodeId) -> bool {
    doc.element(id)
        .and_then(|e| e.attr_ns("", "tabindex"))
        .and_then(browser_dom::parse_html_integer)
        .is_some()
}

/// Whether the element is a focusable area by what it is (HTML §6.6.2),
/// its box aside.
fn focusable_kind(doc: &Document, id: NodeId) -> bool {
    let Some(e) = doc.element(id) else { return false };
    let local = &*e.name.local;
    if e.is_html() {
        if matches!(local, "button" | "input" | "select" | "textarea") {
            if doc.disabled_state(id) == Some(true) {
                return false;
            }
            return !(local == "input" && e.attr_ns("", "type").is_some_and(|t| t.trim().eq_ignore_ascii_case("hidden")));
        }
        if has_tabindex(doc, id) {
            return true;
        }
        let html = |n: NodeId, name: &str| doc.element(n).is_some_and(|e| e.is_html() && &*e.name.local == name);
        return match local {
            "a" | "area" => e.attr_ns("", "href").is_some(),
            "iframe" => true,
            "summary" => doc.parent(id).is_some_and(|p| html(p, "details") && doc.children(p).find(|&c| html(c, "summary")) == Some(id)),
            _ => matches!(e.attr_ns("", "contenteditable").map(str::to_ascii_lowercase).as_deref(), Some("" | "true" | "plaintext-only")),
        };
    }
    if has_tabindex(doc, id) {
        return true;
    }
    &*e.name.ns == SVG && local == "a" && (e.attr_ns("", "href").is_some() || e.attr_ns("http://www.w3.org/1999/xlink", "href").is_some())
}

/// Whether the element is being rendered: it has a box. Without a view
/// (no layout to ask) every connected element counts.
fn rendered(id: NodeId, context: &mut Context) -> JsResult<bool> {
    let found = crate::view::with_layout(context, |view, doc, _| {
        if view.layout.is_none() {
            return true;
        }
        view.own_rect(id).is_some() || !view.rects_of(doc, id).is_empty()
    })?;
    Ok(found.unwrap_or(true))
}

fn this_element(this: &JsValue, context: &mut Context) -> JsResult<NodeId> {
    let id = node_id_of(this, context)?.ok_or_else(illegal_invocation)?;
    let shared = dom(context)?;
    let dom = shared.borrow();
    match dom.doc.element(id) {
        Some(e) if e.is_html() || &*e.name.ns == SVG || &*e.name.ns == MATHML => Ok(id),
        _ => Err(illegal_invocation()),
    }
}

/// The interaction state follows focus, so `:focus` and `:focus-within`
/// match in this task; the styles are computed again when next read.
fn mark(target: Option<NodeId>, context: &mut Context) -> JsResult<()> {
    let shared = dom(context)?;
    let mut guard = shared.borrow_mut();
    let dom = &mut *guard;
    let visible = dom.states.has_any(ElementStates::FOCUS_VISIBLE);
    dom.states.set_single(target, ElementStates::FOCUS);
    dom.states.set_chain(&dom.doc, target, ElementStates::FOCUS_WITHIN);
    dom.states.set_single(if visible { target } else { None }, ElementStates::FOCUS_VISIBLE);
    if let Some(view) = dom.view.as_mut() {
        view.clean_generation = None;
    }
    Ok(())
}

fn fire(kind: &str, at: NodeId, bubbles: bool, related: Option<NodeId>, class: UiClass, context: &mut Context) -> JsResult<()> {
    let related = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        if !live(&dom.doc, at) {
            return Ok(());
        }
        related.filter(|&r| live(&dom.doc, r))
    };
    let init = UiEventInit { class, bubbles, related_target: related.map(EventTargetRef::Node), ..UiEventInit::default() };
    let event = crate::events::new_event(kind, init, context)?;
    crate::events::dispatch(&event, EventTargetRef::Node(at), None, context)?;
    Ok(())
}

/// HTML's focus update steps for a script's change: the old element
/// loses focus (`change` for an edited text control, `blur`, `focusout`)
/// with nothing focused meanwhile, then the new one gets it (`focus`,
/// `focusin`). A listener that moved focus itself has the last word.
fn update(new: Option<NodeId>, scroll: bool, context: &mut Context) -> JsResult<()> {
    let shared = focus_state(context)?;
    let old = {
        let doc_shared = dom(context)?;
        let dom = doc_shared.borrow();
        shared.borrow().current.filter(|&o| live(&dom.doc, o))
    };
    if old == new {
        return Ok(());
    }
    if let Some(old) = old {
        let edited = std::mem::take(&mut shared.borrow_mut().edited);
        if edited {
            fire("change", old, true, None, UiClass::Plain, context)?;
        }
        {
            let mut state = shared.borrow_mut();
            state.current = None;
            state.changed = true;
            state.scroll = false;
        }
        mark(None, context)?;
        fire("blur", old, false, new, UiClass::Focus, context)?;
        fire("focusout", old, true, new, UiClass::Focus, context)?;
        if shared.borrow().current.is_some() {
            return Ok(());
        }
    } else {
        let mut state = shared.borrow_mut();
        state.current = None;
        state.edited = false;
    }
    let Some(new) = new else { return Ok(()) };
    let still = {
        let doc_shared = dom(context)?;
        let dom = doc_shared.borrow();
        live(&dom.doc, new) && focusable_kind(&dom.doc, new)
    };
    if !still {
        return Ok(());
    }
    {
        let mut state = shared.borrow_mut();
        state.current = Some(new);
        state.changed = true;
        state.scroll = scroll;
    }
    mark(Some(new), context)?;
    fire("focus", new, false, old, UiClass::Focus, context)?;
    fire("focusin", new, true, old, UiClass::Focus, context)?;
    Ok(())
}

/// Focus `id` as `focus()` would, scrolling it into view: what reporting
/// a form's first invalid control does.
pub(crate) fn focus_node(id: NodeId, context: &mut Context) -> JsResult<()> {
    let able = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        live(&dom.doc, id) && focusable_kind(&dom.doc, id)
    };
    if !able || !rendered(id, context)? {
        return Ok(());
    }
    update(Some(id), true, context)
}

/// `focus(options)`.
fn focus(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_element(this, context)?;
    let options = args.get_or_undefined(0);
    let mut prevent_scroll = false;
    if let Some(options) = options.as_object() {
        // `FocusOptions`, its members by name.
        options.get(js_string!("focusVisible"), context)?;
        prevent_scroll = options.get(js_string!("preventScroll"), context)?.to_boolean();
    } else if !options.is_null_or_undefined() {
        return Err(JsNativeError::typ()
            .with_message("Failed to execute 'focus' on 'HTMLElement': The provided value is not of type 'FocusOptions'.")
            .into());
    }
    let able = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        live(&dom.doc, id) && focusable_kind(&dom.doc, id)
    };
    if !able || !rendered(id, context)? {
        return Ok(JsValue::undefined());
    }
    let shared = focus_state(context)?;
    if shared.borrow().current == Some(id) {
        // Focused already: only the scroll is asked for again.
        if !prevent_scroll {
            let mut state = shared.borrow_mut();
            state.changed = true;
            state.scroll = true;
        }
        return Ok(JsValue::undefined());
    }
    update(Some(id), !prevent_scroll, context)?;
    Ok(JsValue::undefined())
}

/// `blur()`: the focused element gives focus up; any other does nothing.
fn blur(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = this_element(this, context)?;
    if focus_state(context)?.borrow().current == Some(id) {
        update(None, false, context)?;
    }
    Ok(JsValue::undefined())
}

fn this_document(this: &JsValue, context: &mut Context) -> JsResult<()> {
    let id = node_id_of(this, context)?.ok_or_else(illegal_invocation)?;
    let shared = dom(context)?;
    let dom = shared.borrow();
    if id == dom.doc.root() { Ok(()) } else { Err(illegal_invocation()) }
}

/// `document.activeElement`: the focused element, else `body`, else null.
fn active_element(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    this_document(this, context)?;
    let current = focus_state(context)?.borrow().current;
    let found = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        let doc = &dom.doc;
        current.filter(|&c| live(doc, c)).or_else(|| {
            let html = |n: NodeId, name: &str| doc.element(n).is_some_and(|e| e.is_html() && &*e.name.local == name);
            let root = doc.children(doc.root()).find(|&c| html(c, "html"))?;
            doc.children(root).find(|&c| html(c, "body") || html(c, "frameset"))
        })
    };
    match found {
        Some(id) => crate::dom::wrap(id, context),
        None => Ok(JsValue::null()),
    }
}

/// `document.hasFocus()`.
fn has_focus(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    this_document(this, context)?;
    Ok(focus_state(context)?.borrow().window.into())
}

fn method(object: &JsObject, name: &str, function: NativeFunction, context: &mut Context) -> JsResult<()> {
    let function = FunctionObjectBuilder::new(context.realm(), function).name(JsString::from(name)).length(0).build();
    object.define_property_or_throw(
        JsString::from(name),
        PropertyDescriptor::builder().value(function).writable(true).enumerable(true).configurable(true),
        context,
    )?;
    Ok(())
}

/// Register the members; after the element interfaces.
pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    let shared: SharedFocus = Rc::new(RefCell::new(FocusState::default()));
    context.insert_data(shared);
    let (html, _) = crate::dom::html_element_interface(context)?;
    let mut protos = vec![html];
    protos.extend(crate::elements::prototype("SVGElement", context));
    protos.extend(crate::elements::prototype("MathMLElement", context));
    for proto in protos {
        method(&proto, "focus", NativeFunction::from_fn_ptr(focus), context)?;
        method(&proto, "blur", NativeFunction::from_fn_ptr(blur), context)?;
    }
    let (_, _, document) = crate::dom::node_element_document_prototypes(context)?;
    let get = crate::getter(context, "activeElement", NativeFunction::from_fn_ptr(active_element));
    document.define_property_or_throw(
        js_string!("activeElement"),
        PropertyDescriptor::builder().get(get).enumerable(true).configurable(true),
        context,
    )?;
    method(&document, "hasFocus", NativeFunction::from_fn_ptr(has_focus), context)?;
    Ok(())
}
