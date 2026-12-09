//! The rest of `window` (roadmap 19d): `requestIdleCallback`, the
//! members a page with one window has (`name`, `status`, `origin`,
//! `length`, `opener`, `closed`, `frameElement`, `isSecureContext`,
//! `crossOriginIsolated`, `event`), the dialogs and `open` as a browser
//! that shows none answers them, the interface objects of the global,
//! `navigator`, `location`, `screen` and the document, the small event
//! classes, and `SVGElement`'s `className` and `ownerSVGElement`.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use boa_engine::class::{Class, ClassBuilder};
use boa_engine::job::{Job, NativeJob, TimeoutJob};
use boa_engine::object::FunctionObjectBuilder;
use boa_engine::property::{Attribute, PropertyDescriptor};
use boa_engine::{Context, JsArgs, JsData, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, Source, js_string};
use boa_gc::{Finalize, Trace};

use crate::dom::{dom, illegal_invocation};
use crate::{getter, host_state, js_str, setter};

fn type_error(message: impl Into<String>) -> JsError {
    JsNativeError::typ().with_message(message.into()).into()
}

fn prototype<C: Class>(context: &mut Context) -> JsResult<JsObject> {
    context
        .get_global_class::<C>()
        .map(|c| c.prototype())
        .ok_or_else(|| JsNativeError::typ().with_message(format!("{} is not registered", C::NAME)).into())
}

#[derive(Default)]
struct WindowState {
    name: String,
    status: String,
    next_idle: u32,
    /// The idle requests made since the last idle period began, in order.
    pending: Vec<(u32, JsObject)>,
    /// Those of the idle period under way that have not run yet.
    runnable: VecDeque<(u32, JsObject)>,
}

/// `window.name`, for the tab to carry to the next document.
pub(crate) fn window_name(context: &Context) -> String {
    context.get_data::<SharedWindow>().map(|s| s.borrow().name.clone()).unwrap_or_default()
}

pub(crate) fn set_window_name(context: &Context, name: String) {
    if let Some(shared) = context.get_data::<SharedWindow>() {
        shared.borrow_mut().name = name;
    }
}

/// Whether an idle callback waits for an idle period.
pub(crate) fn idle_waiting(context: &Context) -> bool {
    context.get_data::<SharedWindow>().is_some_and(|s| {
        let state = s.borrow();
        !state.pending.is_empty() || !state.runnable.is_empty()
    })
}

/// An idle period begins: the requests made so far are its callbacks,
/// after those a period before it left.
pub(crate) fn start_idle_period(context: &Context) {
    if let Some(shared) = context.get_data::<SharedWindow>() {
        let mut state = shared.borrow_mut();
        let pending = std::mem::take(&mut state.pending);
        state.runnable.extend(pending);
    }
}

/// Run the idle period's next callback with the period's `deadline`.
/// False when none is left.
pub(crate) fn run_idle_callback(deadline: Instant, context: &mut Context) -> bool {
    let Ok(shared) = window_state(context) else { return false };
    let next = shared.borrow_mut().runnable.pop_front();
    let Some((_, callback)) = next else { return false };
    invoke_idle(&callback, deadline, false, context);
    true
}

fn invoke_idle(callback: &JsObject, until: Instant, timed_out: bool, context: &mut Context) {
    let Ok(proto) = prototype::<IdleDeadlineData>(context) else { return };
    let deadline = JsObject::from_proto_and_data(proto, IdleDeadlineData { until, timed_out });
    if let Err(err) = callback.call(&JsValue::undefined(), &[deadline.into()], context) {
        crate::errors::report_exception(&err, context);
    }
}

type SharedWindow = Rc<RefCell<WindowState>>;

fn window_state(context: &mut Context) -> JsResult<SharedWindow> {
    context
        .get_data::<SharedWindow>()
        .cloned()
        .ok_or_else(|| JsNativeError::error().with_message("no window").into())
}

// ----- idle callbacks -----

/// How long an idle period is at most (the Idle Callbacks specification's
/// 50 ms).
pub(crate) const IDLE_PERIOD: Duration = Duration::from_millis(50);

#[derive(Debug, Trace, Finalize, JsData)]
struct IdleDeadlineData {
    #[unsafe_ignore_trace]
    until: Instant,
    /// The callback runs because its `timeout` ran out, not in an idle
    /// period: no time remains.
    #[unsafe_ignore_trace]
    timed_out: bool,
}

impl Class for IdleDeadlineData {
    const NAME: &'static str = "IdleDeadline";

    fn init(class: &mut ClassBuilder<'_>) -> JsResult<()> {
        let get = getter(class.context(), "didTimeout", NativeFunction::from_fn_ptr(deadline_did_timeout));
        class.accessor(js_string!("didTimeout"), Some(get), None, Attribute::ENUMERABLE | Attribute::CONFIGURABLE);
        Ok(())
    }

    fn data_constructor(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<Self> {
        Err(type_error("Illegal constructor"))
    }

    fn construct(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsObject> {
        Err(type_error("Illegal constructor"))
    }
}

fn this_deadline(this: &JsValue) -> JsResult<(Instant, bool)> {
    let object = this.as_object().ok_or_else(illegal_invocation)?;
    let data = object.downcast_ref::<IdleDeadlineData>().ok_or_else(illegal_invocation)?;
    Ok((data.until, data.timed_out))
}

fn deadline_did_timeout(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(this_deadline(this)?.1.into())
}

fn deadline_time_remaining(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    let (until, timed_out) = this_deadline(this)?;
    if timed_out {
        return Ok(0.into());
    }
    Ok((until.saturating_duration_since(Instant::now()).as_secs_f64() * 1000.0).into())
}

/// `requestIdleCallback(callback, options)`: the callback runs in the
/// next idle period (the event loop has no task due), or when its
/// `timeout` runs out first.
fn request_idle_callback(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    const WHAT: &str = "Failed to execute 'requestIdleCallback' on 'Window'";
    if args.is_empty() {
        return Err(type_error(format!("{WHAT}: 1 argument required, but only 0 present.")));
    }
    let Some(callback) = args[0].as_object().filter(JsObject::is_callable) else {
        return Err(type_error(format!("{WHAT}: parameter 1 is not of type 'Function'.")));
    };
    // The options dictionary.
    let options = args.get_or_undefined(1);
    let mut timeout = 0;
    if let Some(options) = options.as_object() {
        let given = options.get(js_string!("timeout"), context)?;
        if !given.is_undefined() {
            timeout = given.to_u32(context)?;
        }
    } else if !options.is_null_or_undefined() {
        return Err(type_error(format!("{WHAT}: The provided value is not of type 'IdleRequestOptions'.")));
    }
    let shared = window_state(context)?;
    let handle = {
        let mut state = shared.borrow_mut();
        state.next_idle += 1;
        let handle = state.next_idle;
        state.pending.push((handle, callback));
        handle
    };
    if timeout > 0 {
        // Still waiting when the timeout runs out: it runs then.
        let job = NativeJob::new(move |context| {
            if let Some(callback) = take_idle(handle, context)? {
                invoke_idle(&callback, Instant::now(), true, context);
            }
            Ok(JsValue::undefined())
        });
        context.enqueue_job(Job::TimeoutJob(TimeoutJob::new(job, u64::from(timeout))));
    }
    Ok(handle.into())
}

/// Take the request `handle` out of the lists, if it is still in one.
fn take_idle(handle: u32, context: &mut Context) -> JsResult<Option<JsObject>> {
    let shared = window_state(context)?;
    let mut state = shared.borrow_mut();
    if let Some(at) = state.pending.iter().position(|(h, _)| *h == handle) {
        return Ok(Some(state.pending.remove(at).1));
    }
    if let Some(at) = state.runnable.iter().position(|(h, _)| *h == handle) {
        return Ok(state.runnable.remove(at).map(|(_, callback)| callback));
    }
    Ok(None)
}

fn cancel_idle_callback(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if args.is_empty() {
        return Err(type_error("Failed to execute 'cancelIdleCallback' on 'Window': 1 argument required, but only 0 present."));
    }
    let handle = args[0].to_u32(context)?;
    take_idle(handle, context)?;
    Ok(JsValue::undefined())
}

// ----- members -----

#[derive(Clone, Trace, Finalize)]
enum Member {
    Name,
    Status,
    Event,
}

fn member_get(_: &JsValue, _: &[JsValue], member: &Member, context: &mut Context) -> JsResult<JsValue> {
    Ok(match member {
        Member::Name => js_str(&window_state(context)?.borrow().name),
        Member::Status => js_str(&window_state(context)?.borrow().status),
        Member::Event => dom(context)?.borrow().events.current.clone().map_or(JsValue::undefined(), JsValue::from),
    })
}

fn member_set(_: &JsValue, args: &[JsValue], member: &Member, context: &mut Context) -> JsResult<JsValue> {
    let text = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    let shared = window_state(context)?;
    match member {
        Member::Name => shared.borrow_mut().name = text,
        Member::Status => shared.borrow_mut().status = text,
        Member::Event => {}
    }
    Ok(JsValue::undefined())
}

/// Whether the document is a secure context: its URL is potentially
/// trustworthy (Secure Contexts §3.1) - there is one window, so no
/// ancestor to ask.
fn is_secure(url: &url::Url) -> bool {
    match url.scheme() {
        "https" | "wss" | "file" => true,
        "http" | "ws" => match url.host() {
            Some(url::Host::Domain(host)) => {
                let host = host.trim_end_matches('.').to_ascii_lowercase();
                host == "localhost" || host.ends_with(".localhost")
            }
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        },
        _ => false,
    }
}

#[derive(Clone, Trace, Finalize)]
enum Fixed {
    Origin,
    IsSecureContext,
}

fn fixed_get(_: &JsValue, _: &[JsValue], which: &Fixed, context: &mut Context) -> JsResult<JsValue> {
    let host = host_state(context)?;
    let url = crate::current_url(&host.borrow().info);
    Ok(match which {
        Fixed::Origin => js_str(&url.origin().ascii_serialization()),
        Fixed::IsSecureContext => is_secure(&url).into(),
    })
}

/// A `[Replaceable]` attribute's setter: the assignment defines an own
/// data property over the accessor.
fn replace(_: &JsValue, args: &[JsValue], name: &JsString, context: &mut Context) -> JsResult<JsValue> {
    context.global_object().define_property_or_throw(
        name.clone(),
        PropertyDescriptor::builder().value(args.get_or_undefined(0).clone()).writable(true).enumerable(true).configurable(true),
        context,
    )?;
    Ok(JsValue::undefined())
}

/// What a dialog answers in a browser that shows none (as when a page
/// may not show them): `alert` and `print` return, `confirm` is false,
/// `prompt` is null, `open` is null (a blocked popup).
#[derive(Clone, Trace, Finalize)]
enum Dialog {
    Alert,
    Confirm,
    Prompt,
    Print,
    Open,
    /// `focus()`, `blur()` and `close()`: nothing for a tab's own window
    /// that no script opened.
    Nothing,
}

fn dialog(_: &JsValue, args: &[JsValue], kind: &Dialog, context: &mut Context) -> JsResult<JsValue> {
    // The arguments are converted as WebIDL does, whatever happens next.
    match kind {
        Dialog::Alert | Dialog::Confirm | Dialog::Prompt | Dialog::Open => {
            for arg in args.iter().take(if matches!(kind, Dialog::Alert | Dialog::Confirm) { 1 } else { 3 }) {
                if !arg.is_undefined() {
                    arg.to_string(context)?;
                }
            }
        }
        Dialog::Print | Dialog::Nothing => {}
    }
    Ok(match kind {
        Dialog::Confirm => false.into(),
        Dialog::Prompt | Dialog::Open => JsValue::null(),
        _ => JsValue::undefined(),
    })
}

// ----- interface objects -----

fn illegal_constructor(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Err(type_error("Illegal constructor"))
}

/// An interface object that cannot be constructed, with its prototype
/// (under `parent`'s when there is one), on `window`.
pub(crate) fn interface(name: &str, parent: Option<(JsObject, JsObject)>, context: &mut Context) -> JsResult<JsObject> {
    interface_with(name, parent, NativeFunction::from_fn_ptr(illegal_constructor), context)
}

/// `interface` with the function `new Name()` runs (called with the new
/// target as `this`; it returns the object).
pub(crate) fn interface_with(name: &str, parent: Option<(JsObject, JsObject)>, construct: NativeFunction, context: &mut Context) -> JsResult<JsObject> {
    let constructor: JsObject = FunctionObjectBuilder::new(context.realm(), construct)
        .name(JsString::from(name))
        .length(0)
        .constructor(true)
        .build()
        .into();
    let proto = JsObject::with_object_proto(context.intrinsics());
    if let Some((parent_proto, parent_constructor)) = parent {
        proto.set_prototype(Some(parent_proto));
        constructor.set_prototype(Some(parent_constructor));
    }
    constructor.define_property_or_throw(
        js_string!("prototype"),
        PropertyDescriptor::builder().value(proto.clone()).writable(false).enumerable(false).configurable(false),
        context,
    )?;
    proto.define_property_or_throw(
        js_string!("constructor"),
        PropertyDescriptor::builder().value(constructor.clone()).writable(true).enumerable(false).configurable(true),
        context,
    )?;
    crate::elements::tag(&proto, name, context)?;
    context.global_object().define_property_or_throw(
        JsString::from(name),
        PropertyDescriptor::builder().value(constructor).writable(true).enumerable(false).configurable(true),
        context,
    )?;
    Ok(proto)
}

/// A member of `navigator` or `screen` on its interface's prototype.
#[derive(Clone, Trace, Finalize)]
struct Hoisted {
    public: JsObject,
    backing: JsObject,
    key: JsString,
}

fn hoisted_get(this: &JsValue, _: &[JsValue], member: &Hoisted, context: &mut Context) -> JsResult<JsValue> {
    if !this.as_object().is_some_and(|o| JsObject::equals(&o, &member.public)) {
        return Err(illegal_invocation());
    }
    member.backing.get(member.key.clone(), context)
}

fn class_pair(name: &str, context: &mut Context) -> JsResult<Option<(JsObject, JsObject)>> {
    let Some(constructor) = context.global_object().get(JsString::from(name), context)?.as_object() else { return Ok(None) };
    let Some(proto) = constructor.get(js_string!("prototype"), context)?.as_object() else { return Ok(None) };
    Ok(Some((proto, constructor)))
}

// ----- the small event classes -----

#[derive(Clone, Copy, PartialEq)]
enum FieldKind {
    Text,
    /// A `USVString`.
    Usv,
    /// A `double`: finite.
    Double,
    Flag,
    /// An `unsigned short`.
    Short,
}

struct EventSpec {
    name: &'static str,
    /// The init dictionary's members, by name as WebIDL reads them.
    fields: &'static [(&'static str, FieldKind)],
}

const EVENT_SPECS: &[EventSpec] = &[
    EventSpec { name: "AnimationEvent", fields: &[("animationName", FieldKind::Text), ("elapsedTime", FieldKind::Double), ("pseudoElement", FieldKind::Text)] },
    EventSpec { name: "TransitionEvent", fields: &[("elapsedTime", FieldKind::Double), ("propertyName", FieldKind::Text), ("pseudoElement", FieldKind::Text)] },
    EventSpec { name: "PageTransitionEvent", fields: &[("persisted", FieldKind::Flag)] },
    EventSpec { name: "CloseEvent", fields: &[("code", FieldKind::Short), ("reason", FieldKind::Usv), ("wasClean", FieldKind::Flag)] },
    EventSpec { name: "ToggleEvent", fields: &[("newState", FieldKind::Text), ("oldState", FieldKind::Text)] },
];

#[derive(Trace, Finalize, JsData)]
struct SimpleFields {
    #[unsafe_ignore_trace]
    spec: usize,
    values: Vec<JsValue>,
}

#[derive(Debug, Trace, Finalize, JsData)]
struct SimpleEvent<const N: usize>;

impl<const N: usize> Class for SimpleEvent<N> {
    const NAME: &'static str = EVENT_SPECS[N].name;
    const LENGTH: usize = 1;

    fn init(class: &mut ClassBuilder<'_>) -> JsResult<()> {
        for (index, (name, _)) in EVENT_SPECS[N].fields.iter().enumerate() {
            let get = getter(class.context(), name, NativeFunction::from_copy_closure_with_captures(simple_field, (N, index)));
            class.accessor(JsString::from(*name), Some(get), None, Attribute::ENUMERABLE | Attribute::CONFIGURABLE);
        }
        Ok(())
    }

    fn data_constructor(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<Self> {
        Err(type_error("Illegal constructor"))
    }

    fn construct(new_target: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsObject> {
        let what = format!("Failed to construct '{}'", Self::NAME);
        if new_target.is_undefined() {
            return Err(type_error(format!("{what}: Please use the 'new' operator")));
        }
        if args.is_empty() {
            return Err(type_error(format!("{what}: 1 argument required, but only 0 present.")));
        }
        let proto = match new_target.as_object() {
            Some(o) => o.get(js_string!("prototype"), context)?.as_object(),
            None => None,
        };
        let proto = match proto {
            Some(p) => p,
            None => prototype::<Self>(context)?,
        };
        let init = args.get_or_undefined(1).clone();
        let members = move |context: &mut Context| -> JsResult<JsValue> {
            if !init.is_null_or_undefined() && !init.is_object() {
                return Err(type_error(format!("{what}: The provided value is not of type '{}Init'.", Self::NAME)));
            }
            let mut values = Vec::new();
            for (name, kind) in EVENT_SPECS[N].fields {
                let given = match init.as_object() {
                    Some(init) => init.get(JsString::from(*name), context)?,
                    None => JsValue::undefined(),
                };
                values.push(match kind {
                    _ if given.is_undefined() => match kind {
                        FieldKind::Text | FieldKind::Usv => js_str(""),
                        FieldKind::Double | FieldKind::Short => 0.into(),
                        FieldKind::Flag => false.into(),
                    },
                    FieldKind::Text => given.to_string(context)?.into(),
                    FieldKind::Usv => js_str(&String::from_utf16_lossy(&given.to_string(context)?.to_vec())),
                    FieldKind::Double => {
                        let number = given.to_number(context)?;
                        if !number.is_finite() {
                            return Err(type_error(format!("{what}: The provided double value is non-finite.")));
                        }
                        number.into()
                    }
                    FieldKind::Flag => given.to_boolean().into(),
                    FieldKind::Short => i32::from(given.to_u32(context)? as u16).into(),
                });
            }
            Ok(JsObject::from_proto_and_data(None, SimpleFields { spec: N, values }).into())
        };
        crate::events::constructed_event_with(args, proto, members, context)
    }
}

fn simple_field(this: &JsValue, _: &[JsValue], at: &(usize, usize), _: &mut Context) -> JsResult<JsValue> {
    let slot = crate::events::event_value(this).and_then(|v| v.as_object()).ok_or_else(illegal_invocation)?;
    let fields = slot.downcast_ref::<SimpleFields>().ok_or_else(illegal_invocation)?;
    if fields.spec != at.0 {
        return Err(illegal_invocation());
    }
    Ok(fields.values.get(at.1).cloned().unwrap_or_default())
}

fn register_event<const N: usize>(context: &mut Context) -> JsResult<()> {
    context.register_global_class::<SimpleEvent<N>>()?;
    crate::events::inherit::<SimpleEvent<N>, crate::events::EventData>(context);
    let proto = prototype::<SimpleEvent<N>>(context)?;
    crate::elements::tag(&proto, EVENT_SPECS[N].name, context)
}

// ----- SVG -----

/// `SVGElement`'s `className` (an `SVGAnimatedString` over the `class`
/// attribute) and `ownerSVGElement`, on the engine's own DOM members.
const SVG_SOURCE: &str = r#"(function (SVGElement, Element, Node) {
    const describe = Object.getOwnPropertyDescriptor, define = Object.defineProperty, apply = Reflect.apply, TE = TypeError;
    const getAttribute = Element.prototype.getAttribute, setAttribute = Element.prototype.setAttribute;
    const namespaceOf = describe(Element.prototype, 'namespaceURI').get, localNameOf = describe(Element.prototype, 'localName').get;
    const parentOf = describe(Node.prototype, 'parentNode').get;
    const SVG = 'http://www.w3.org/2000/svg';
    const owners = new WeakMap(), made = new WeakMap();
    const weakGet = WeakMap.prototype.get, weakSet = WeakMap.prototype.set;
    function svgElement(e) {
        let ns;
        try { ns = apply(namespaceOf, e, []); } catch (x) { throw new TE('Illegal invocation'); }
        if (ns !== SVG) throw new TE('Illegal invocation');
        return e;
    }
    function owner(s) {
        const e = apply(weakGet, owners, [s]);
        if (e === undefined) throw new TE('Illegal invocation');
        return e;
    }
    function value(s) { const v = apply(getAttribute, owner(s), ['class']); return v === null ? '' : v; }
    function SVGAnimatedString() { throw new TE('Illegal constructor'); }
    const proto = SVGAnimatedString.prototype;
    define(proto, 'baseVal', { get: function () { return value(this); }, set: function (v) { apply(setAttribute, owner(this), ['class', '' + v]); }, enumerable: true, configurable: true });
    define(proto, 'animVal', { get: function () { return value(this); }, enumerable: true, configurable: true });
    define(proto, Symbol.toStringTag, { value: 'SVGAnimatedString', configurable: true });
    define(SVGElement.prototype, 'className', { get: function () {
        svgElement(this);
        let s = apply(weakGet, made, [this]);
        if (s === undefined) {
            s = Object.create(proto);
            apply(weakSet, owners, [s, this]);
            apply(weakSet, made, [this, s]);
        }
        return s;
    }, enumerable: true, configurable: true });
    function nearestSvg(e) {
        svgElement(e);
        for (let p = apply(parentOf, e, []); p !== null; p = apply(parentOf, p, [])) {
            let ns;
            try { ns = apply(namespaceOf, p, []); } catch (x) { return null; }
            if (ns === SVG && apply(localNameOf, p, []) === 'svg') return p;
        }
        return null;
    }
    define(SVGElement.prototype, 'ownerSVGElement', { get: function () { return nearestSvg(this); }, enumerable: true, configurable: true });
    define(SVGElement.prototype, 'viewportElement', { get: function () { return nearestSvg(this); }, enumerable: true, configurable: true });
    return SVGAnimatedString;
})"#;

/// `DataTransfer` with its item list, items and `FileList` (HTML §6.11.3),
/// `ClipboardEvent` (Clipboard API), `DragEvent` and `BeforeUnloadEvent`,
/// over the engine's `Event` and `MouseEvent`.
const TRANSFER_SOURCE: &str = r#"(function (Event, MouseEvent, File, Element, setTimeout, DOMException) {
    const TE = TypeError, define = Object.defineProperty, apply = Reflect.apply, create = Object.create, freeze = Object.freeze;
    const WM = WeakMap, wmGet = WM.prototype.get, wmSet = WM.prototype.set;
    const state = new WM();
    const hasInstance = Function.prototype[Symbol.hasInstance], values = Array.prototype.values, splice = Array.prototype.splice;
    const lower = String.prototype.toLowerCase, split = String.prototype.split, charAt = String.prototype.charAt;
    function isObject(v) { return v !== null && (typeof v === 'object' || typeof v === 'function'); }
    function st(o, kind) {
        const s = isObject(o) ? apply(wmGet, state, [o]) : undefined;
        if (s === undefined || s.kind !== kind) throw new TE('Illegal invocation');
        return s;
    }
    function make(C, s) { const o = create(C.prototype); apply(wmSet, state, [o, s]); return o; }
    function tag(C, name) { define(C.prototype, Symbol.toStringTag, { value: name, configurable: true }); }
    function accessor(C, name, get, set) { define(C.prototype, name, { get: get, set: set, enumerable: true, configurable: true }); }
    function method(C, name, f) { define(C.prototype, name, { value: f, writable: true, enumerable: typeof name === 'string', configurable: true }); }
    function need(n, given, what) {
        if (given < n) throw new TE("Failed to execute " + what + ": " + n + " argument" + (n > 1 ? 's' : '') + " required, but only " + given + " present.");
    }
    function shown(o, i, v) { define(o, i, { value: v, writable: false, enumerable: true, configurable: true }); }

    function FileList() { throw new TE('Illegal constructor'); }
    accessor(FileList, 'length', function () { return st(this, 'FileList').list.length; });
    method(FileList, 'item', function item(index) {
        const s = st(this, 'FileList');
        need(1, arguments.length, "'item' on 'FileList'");
        const f = s.list[index >>> 0];
        return f === undefined ? null : f;
    });
    method(FileList, Symbol.iterator, values);
    tag(FileList, 'FileList');

    function DataTransferItem() { throw new TE('Illegal constructor'); }
    accessor(DataTransferItem, 'kind', function () { const i = st(this, 'DataTransferItem').item; return i.removed ? '' : i.kind; });
    accessor(DataTransferItem, 'type', function () { const i = st(this, 'DataTransferItem').item; return i.removed ? '' : i.type; });
    method(DataTransferItem, 'getAsString', function getAsString(callback) {
        const i = st(this, 'DataTransferItem').item;
        need(1, arguments.length, "'getAsString' on 'DataTransferItem'");
        if (callback === null || callback === undefined) return;
        if (typeof callback !== 'function') throw new TE("Failed to execute 'getAsString' on 'DataTransferItem': parameter 1 is not of type 'Function'.");
        if (i.removed || i.kind !== 'string') return;
        const data = i.data;
        apply(setTimeout, undefined, [function () { callback(data); }, 0]);
    });
    method(DataTransferItem, 'getAsFile', function getAsFile() {
        const i = st(this, 'DataTransferItem').item;
        return !i.removed && i.kind === 'file' ? i.data : null;
    });
    tag(DataTransferItem, 'DataTransferItem');

    function wrapper(item) {
        if (item.wrapper === null) item.wrapper = make(DataTransferItem, { kind: 'DataTransferItem', item: item });
        return item.wrapper;
    }
    // The indexed properties of the item list and the file list follow
    // the items.
    function sync(s) {
        const ls = apply(wmGet, state, [s.list]), fs = apply(wmGet, state, [s.files]);
        const files = [];
        let i;
        for (i = 0; i < s.items.length; i++) {
            shown(s.list, i, wrapper(s.items[i]));
            if (s.items[i].kind === 'file') files[files.length] = s.items[i].data;
        }
        for (; i < ls.count; i++) delete s.list[i];
        ls.count = s.items.length;
        for (i = 0; i < files.length; i++) shown(s.files, i, files[i]);
        for (; i < fs.list.length; i++) delete s.files[i];
        fs.list = files;
        s.types = null;
    }
    function dropString(s, type) {
        for (let i = 0; i < s.items.length; i++) {
            if (s.items[i].kind === 'string' && s.items[i].type === type) {
                s.items[i].removed = true;
                apply(splice, s.items, [i, 1]);
                return true;
            }
        }
        return false;
    }
    function format(f) {
        f = apply(lower, '' + f, []);
        return f === 'text' ? 'text/plain' : f === 'url' ? 'text/uri-list' : f;
    }

    function DataTransferItemList() { throw new TE('Illegal constructor'); }
    accessor(DataTransferItemList, 'length', function () { return st(this, 'DataTransferItemList').owner.items.length; });
    method(DataTransferItemList, 'add', function add(data, type) {
        const s = st(this, 'DataTransferItemList').owner;
        need(1, arguments.length, "'add' on 'DataTransferItemList'");
        let item;
        if (arguments.length > 1) {
            data = '' + data;
            type = apply(lower, '' + type, []);
            for (let i = 0; i < s.items.length; i++) {
                if (s.items[i].kind === 'string' && s.items[i].type === type) {
                    throw new DOMException("Failed to execute 'add' on 'DataTransferItemList': An item already exists for type '" + type + "'.", 'NotSupportedError');
                }
            }
            item = { kind: 'string', type: type, data: data, wrapper: null, removed: false };
        } else {
            if (!isObject(data) || !apply(hasInstance, File, [data])) throw new TE("Failed to execute 'add' on 'DataTransferItemList': parameter 1 is not of type 'File'.");
            item = { kind: 'file', type: apply(lower, '' + data.type, []), data: data, wrapper: null, removed: false };
        }
        s.items[s.items.length] = item;
        sync(s);
        return wrapper(item);
    });
    method(DataTransferItemList, 'remove', function remove(index) {
        const s = st(this, 'DataTransferItemList').owner;
        need(1, arguments.length, "'remove' on 'DataTransferItemList'");
        index = index >>> 0;
        if (index < s.items.length) {
            s.items[index].removed = true;
            apply(splice, s.items, [index, 1]);
            sync(s);
        }
    });
    method(DataTransferItemList, 'clear', function clear() {
        const s = st(this, 'DataTransferItemList').owner;
        for (let i = 0; i < s.items.length; i++) s.items[i].removed = true;
        s.items.length = 0;
        sync(s);
    });
    method(DataTransferItemList, Symbol.iterator, values);
    tag(DataTransferItemList, 'DataTransferItemList');

    const EFFECTS = { none: 1, copy: 1, link: 1, move: 1 };
    const ALLOWED = { none: 1, copy: 1, copyLink: 1, copyMove: 1, link: 1, linkMove: 1, move: 1, all: 1, uninitialized: 1 };
    class DataTransfer {
        constructor() {
            const s = { kind: 'DataTransfer', items: [], list: null, files: null, types: null, dropEffect: 'none', effectAllowed: 'none' };
            s.list = make(DataTransferItemList, { kind: 'DataTransferItemList', owner: s, count: 0 });
            s.files = make(FileList, { kind: 'FileList', list: [] });
            apply(wmSet, state, [this, s]);
        }
    }
    accessor(DataTransfer, 'dropEffect', function () { return st(this, 'DataTransfer').dropEffect; }, function (v) {
        const s = st(this, 'DataTransfer');
        v = '' + v;
        if (EFFECTS[v] === 1) s.dropEffect = v;
    });
    accessor(DataTransfer, 'effectAllowed', function () { return st(this, 'DataTransfer').effectAllowed; }, function (v) {
        const s = st(this, 'DataTransfer');
        v = '' + v;
        if (ALLOWED[v] === 1) s.effectAllowed = v;
    });
    accessor(DataTransfer, 'items', function () { return st(this, 'DataTransfer').list; });
    accessor(DataTransfer, 'types', function () {
        const s = st(this, 'DataTransfer');
        if (s.types === null) {
            const types = [];
            let files = false;
            for (let i = 0; i < s.items.length; i++) {
                if (s.items[i].kind === 'string') types[types.length] = s.items[i].type; else files = true;
            }
            if (files) types[types.length] = 'Files';
            s.types = freeze(types);
        }
        return s.types;
    });
    accessor(DataTransfer, 'files', function () { return st(this, 'DataTransfer').files; });
    method(DataTransfer, 'setDragImage', function setDragImage(image, x, y) {
        st(this, 'DataTransfer');
        need(3, arguments.length, "'setDragImage' on 'DataTransfer'");
        if (!isObject(image) || !apply(hasInstance, Element, [image])) throw new TE("Failed to execute 'setDragImage' on 'DataTransfer': parameter 1 is not of type 'Element'.");
        x | 0; y | 0;
    });
    method(DataTransfer, 'getData', function getData(f) {
        const s = st(this, 'DataTransfer');
        need(1, arguments.length, "'getData' on 'DataTransfer'");
        const url = apply(lower, '' + f, []) === 'url';
        f = format(f);
        for (let i = 0; i < s.items.length; i++) {
            const item = s.items[i];
            if (item.kind !== 'string' || item.type !== f) continue;
            if (!url) return item.data;
            // The first URL of a `text/uri-list`.
            const lines = apply(split, item.data, [/\r\n|\r|\n/]);
            for (let j = 0; j < lines.length; j++) {
                if (lines[j] !== '' && apply(charAt, lines[j], [0]) !== '#') return lines[j];
            }
            return '';
        }
        return '';
    });
    method(DataTransfer, 'setData', function setData(f, data) {
        const s = st(this, 'DataTransfer');
        need(2, arguments.length, "'setData' on 'DataTransfer'");
        f = format(f);
        data = '' + data;
        dropString(s, f);
        s.items[s.items.length] = { kind: 'string', type: f, data: data, wrapper: null, removed: false };
        sync(s);
    });
    method(DataTransfer, 'clearData', function clearData(f) {
        const s = st(this, 'DataTransfer');
        if (f === undefined) {
            for (let i = s.items.length - 1; i >= 0; i--) {
                if (s.items[i].kind === 'string') { s.items[i].removed = true; apply(splice, s.items, [i, 1]); }
            }
        } else {
            dropString(s, format(f));
        }
        sync(s);
    });
    tag(DataTransfer, 'DataTransfer');

    function transferOf(init, member, what) {
        if (init === undefined || init === null) return null;
        const v = init[member];
        if (v === undefined || v === null) return null;
        const s = isObject(v) ? apply(wmGet, state, [v]) : undefined;
        if (s === undefined || s.kind !== 'DataTransfer') {
            throw new TE("Failed to construct '" + what + "': Failed to read the '" + member + "' property from '" + what + "Init': Failed to convert value to 'DataTransfer'.");
        }
        return v;
    }
    class ClipboardEvent extends Event {
        constructor(type, init) {
            super(type, init);
            apply(wmSet, state, [this, { kind: 'ClipboardEvent', transfer: transferOf(init, 'clipboardData', 'ClipboardEvent') }]);
        }
    }
    accessor(ClipboardEvent, 'clipboardData', function () { return st(this, 'ClipboardEvent').transfer; });
    tag(ClipboardEvent, 'ClipboardEvent');
    class DragEvent extends MouseEvent {
        constructor(type, init) {
            super(type, init);
            apply(wmSet, state, [this, { kind: 'DragEvent', transfer: transferOf(init, 'dataTransfer', 'DragEvent') }]);
        }
    }
    accessor(DragEvent, 'dataTransfer', function () { return st(this, 'DragEvent').transfer; });
    tag(DragEvent, 'DragEvent');

    function BeforeUnloadEvent() { throw new TE('Illegal constructor'); }
    BeforeUnloadEvent.prototype = create(Event.prototype, { constructor: { value: BeforeUnloadEvent, writable: true, configurable: true } });
    Object.setPrototypeOf(BeforeUnloadEvent, Event);
    accessor(BeforeUnloadEvent, 'returnValue', function () { return st(this, 'BeforeUnloadEvent').returnValue; }, function (v) { st(this, 'BeforeUnloadEvent').returnValue = '' + v; });
    tag(BeforeUnloadEvent, 'BeforeUnloadEvent');

    return [DataTransfer, DataTransferItem, DataTransferItemList, FileList, ClipboardEvent, DragEvent, BeforeUnloadEvent];
})"#;

const TRANSFER_NAMES: [&str; 7] = ["DataTransfer", "DataTransferItem", "DataTransferItemList", "FileList", "ClipboardEvent", "DragEvent", "BeforeUnloadEvent"];

fn define_function(name: &str, length: usize, function: NativeFunction, context: &mut Context) -> JsResult<()> {
    let function = FunctionObjectBuilder::new(context.realm(), function).name(JsString::from(name)).length(length).build();
    context.global_object().define_property_or_throw(
        JsString::from(name),
        PropertyDescriptor::builder().value(function).writable(true).enumerable(true).configurable(true),
        context,
    )?;
    Ok(())
}

/// Register all of the above; after the DOM, the events and `history`.
pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    let shared: SharedWindow = Rc::new(RefCell::new(WindowState::default()));
    context.insert_data(shared);
    let global = context.global_object();

    // Idle callbacks.
    context.register_global_class::<IdleDeadlineData>()?;
    let deadline = prototype::<IdleDeadlineData>(context)?;
    crate::elements::tag(&deadline, "IdleDeadline", context)?;
    let remaining = FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(deadline_time_remaining))
        .name(js_string!("timeRemaining"))
        .length(0)
        .build();
    deadline.define_property_or_throw(
        js_string!("timeRemaining"),
        PropertyDescriptor::builder().value(remaining).writable(true).enumerable(true).configurable(true),
        context,
    )?;
    define_function("requestIdleCallback", 1, NativeFunction::from_fn_ptr(request_idle_callback), context)?;
    define_function("cancelIdleCallback", 1, NativeFunction::from_fn_ptr(cancel_idle_callback), context)?;

    // The members.
    for (name, member, settable) in [("name", Member::Name, true), ("status", Member::Status, true), ("event", Member::Event, false)] {
        let get = getter(context, name, NativeFunction::from_copy_closure_with_captures(member_get, member.clone()));
        let set = if settable {
            setter(context, name, NativeFunction::from_copy_closure_with_captures(member_set, member))
        } else {
            setter(context, name, NativeFunction::from_copy_closure_with_captures(replace, JsString::from(name)))
        };
        global.define_property_or_throw(
            JsString::from(name),
            PropertyDescriptor::builder().get(get).set(set).enumerable(true).configurable(true),
            context,
        )?;
    }
    for (name, which, replaceable) in [("origin", Fixed::Origin, true), ("isSecureContext", Fixed::IsSecureContext, false)] {
        let get = getter(context, name, NativeFunction::from_copy_closure_with_captures(fixed_get, which));
        let mut descriptor = PropertyDescriptor::builder().get(get).enumerable(true).configurable(true);
        if replaceable {
            descriptor = descriptor.set(setter(context, name, NativeFunction::from_copy_closure_with_captures(replace, JsString::from(name))));
        }
        global.define_property_or_throw(JsString::from(name), descriptor, context)?;
    }
    // One window: no frames, no opener, never closed, never isolated.
    for (name, value, replaceable) in [
        ("length", JsValue::from(0), true),
        ("opener", JsValue::null(), true),
        ("closed", JsValue::from(false), false),
        ("frameElement", JsValue::null(), false),
        ("crossOriginIsolated", JsValue::from(false), false),
    ] {
        let get = getter(context, name, NativeFunction::from_copy_closure_with_captures(|_, _, value, _| Ok(value.clone()), value));
        let mut descriptor = PropertyDescriptor::builder().get(get).enumerable(true).configurable(true);
        if replaceable {
            descriptor = descriptor.set(setter(context, name, NativeFunction::from_copy_closure_with_captures(replace, JsString::from(name))));
        }
        global.define_property_or_throw(JsString::from(name), descriptor, context)?;
    }
    for (name, length, kind) in [
        ("alert", 0, Dialog::Alert),
        ("confirm", 0, Dialog::Confirm),
        ("prompt", 0, Dialog::Prompt),
        ("print", 0, Dialog::Print),
        ("open", 0, Dialog::Open),
        ("focus", 0, Dialog::Nothing),
        ("blur", 0, Dialog::Nothing),
        ("close", 0, Dialog::Nothing),
    ] {
        define_function(name, length, NativeFunction::from_copy_closure_with_captures(dialog, kind), context)?;
    }

    // The interface objects of what is here already.
    // `Window.prototype` goes between the global and its named
    // properties object, which has `EventTarget.prototype` under it.
    let target = class_pair("EventTarget", context)?;
    if let (Some((_, target)), Some(named)) = (target, global.prototype()) {
        let window = interface("Window", Some((named, target)), context)?;
        global.set_prototype(Some(window));
    }
    for (name, object) in [("Navigator", "navigator"), ("Location", "location"), ("Screen", "screen"), ("VisualViewport", "visualViewport")] {
        let parent = if name == "VisualViewport" { class_pair("EventTarget", context)? } else { None };
        let existing = global.get(JsString::from(object), context)?.as_object();
        // An object that has its interface's prototype already keeps it.
        if global.has_own_property(JsString::from(name), context)? {
            continue;
        }
        let proto = interface(name, parent, context)?;
        let Some(existing) = existing else { continue };
        if !matches!(name, "Navigator" | "Screen") {
            existing.set_prototype(Some(proto));
            continue;
        }
        // The members are accessors on the interface's prototype, reading
        // what was built; the object itself has none of its own.
        let public = JsObject::with_null_proto();
        public.set_prototype(Some(proto.clone()));
        for key in existing.own_property_keys(context)? {
            let boa_engine::property::PropertyKey::String(key) = key else { continue };
            let member = key.to_std_string_escaped();
            let get = getter(
                context,
                &member,
                NativeFunction::from_copy_closure_with_captures(hoisted_get, Hoisted { public: public.clone(), backing: existing.clone(), key: key.clone() }),
            );
            proto.define_property_or_throw(key, PropertyDescriptor::builder().get(get).enumerable(true).configurable(true), context)?;
        }
        global.define_property_or_throw(
            JsString::from(object),
            PropertyDescriptor::builder().value(public).writable(false).enumerable(true).configurable(true),
            context,
        )?;
    }
    if let Some(doctype) = crate::elements::prototype("DocumentType", context) {
        crate::dom::define_doctype(&doctype, context)?;
    }
    let document = class_pair("Document", context)?;
    let html_document = interface("HTMLDocument", document, context)?;
    if let Some(document) = global.get(js_string!("document"), context)?.as_object() {
        document.set_prototype(Some(html_document));
    }

    register_event::<0>(context)?;
    register_event::<1>(context)?;
    register_event::<2>(context)?;
    register_event::<3>(context)?;
    register_event::<4>(context)?;

    // The data transfer classes and the events that carry one.
    let mut given = Vec::new();
    for name in ["Event", "MouseEvent", "File", "Element", "setTimeout", "DOMException"] {
        given.push(global.get(JsString::from(name), context)?);
    }
    let factory = context.eval(Source::from_bytes(TRANSFER_SOURCE.as_bytes()))?;
    if let Some(factory) = factory.as_object()
        && let Some(made) = factory.call(&JsValue::undefined(), &given, context)?.as_object()
    {
        for (index, name) in TRANSFER_NAMES.into_iter().enumerate() {
            // A class the engine has already keeps its place.
            if global.has_own_property(JsString::from(name), context)? {
                continue;
            }
            let class = made.get(index as u32, context)?;
            global.define_property_or_throw(
                JsString::from(name),
                PropertyDescriptor::builder().value(class).writable(true).enumerable(false).configurable(true),
                context,
            )?;
        }
    }

    // SVG.
    let (Some((svg, _)), Some((element, _)), Some((node, _))) = (class_pair("SVGElement", context)?, class_pair("Element", context)?, class_pair("Node", context)?) else {
        return Ok(());
    };
    let (svg, element, node) = (svg.get(js_string!("constructor"), context)?, element.get(js_string!("constructor"), context)?, node.get(js_string!("constructor"), context)?);
    let factory = context.eval(Source::from_bytes(SVG_SOURCE.as_bytes()))?;
    if let Some(factory) = factory.as_object() {
        let animated = factory.call(&JsValue::undefined(), &[svg, element, node], context)?;
        global.define_property_or_throw(
            js_string!("SVGAnimatedString"),
            PropertyDescriptor::builder().value(animated).writable(true).enumerable(false).configurable(true),
            context,
        )?;
    }
    Ok(())
}
