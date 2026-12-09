//! The rest of `window` (roadmap 19d): `requestIdleCallback`, the
//! members a page with one window has (`name`, `status`, `origin`,
//! `length`, `opener`, `closed`, `frameElement`, `isSecureContext`,
//! `crossOriginIsolated`, `event`), the dialogs and `open` as a browser
//! that shows none answers them, the interface objects of the global,
//! `navigator`, `location`, `screen` and the document, the small event
//! classes, and `SVGElement`'s `className` and `ownerSVGElement`.

use std::cell::RefCell;
use std::collections::HashMap;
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
    idle: HashMap<u32, JsObject>,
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
const IDLE_PERIOD: Duration = Duration::from_millis(50);

#[derive(Debug, Trace, Finalize, JsData)]
struct IdleDeadlineData {
    #[unsafe_ignore_trace]
    until: Instant,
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

fn this_deadline(this: &JsValue) -> JsResult<Instant> {
    let object = this.as_object().ok_or_else(illegal_invocation)?;
    let data = object.downcast_ref::<IdleDeadlineData>().ok_or_else(illegal_invocation)?;
    Ok(data.until)
}

/// The callback runs in the idle period it was queued for, never because
/// its `timeout` ran out.
fn deadline_did_timeout(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    this_deadline(this)?;
    Ok(false.into())
}

fn deadline_time_remaining(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    let until = this_deadline(this)?;
    Ok((until.saturating_duration_since(Instant::now()).as_secs_f64() * 1000.0).into())
}

/// `requestIdleCallback(callback, options)`: the callback runs as a task
/// of its own once the tasks due before it have run, with a deadline one
/// idle period away.
fn request_idle_callback(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    const WHAT: &str = "Failed to execute 'requestIdleCallback' on 'Window'";
    if args.is_empty() {
        return Err(type_error(format!("{WHAT}: 1 argument required, but only 0 present.")));
    }
    let Some(callback) = args[0].as_object().filter(JsObject::is_callable) else {
        return Err(type_error(format!("{WHAT}: parameter 1 is not of type 'Function'.")));
    };
    // The options dictionary: `timeout` is read and converted.
    let options = args.get_or_undefined(1);
    if let Some(options) = options.as_object() {
        let timeout = options.get(js_string!("timeout"), context)?;
        if !timeout.is_undefined() {
            timeout.to_u32(context)?;
        }
    } else if !options.is_null_or_undefined() {
        return Err(type_error(format!("{WHAT}: The provided value is not of type 'IdleRequestOptions'.")));
    }
    let shared = window_state(context)?;
    let handle = {
        let mut state = shared.borrow_mut();
        state.next_idle += 1;
        let handle = state.next_idle;
        state.idle.insert(handle, callback);
        handle
    };
    let job = NativeJob::new(move |context| {
        let callback = window_state(context)?.borrow_mut().idle.remove(&handle);
        if let Some(callback) = callback {
            let proto = prototype::<IdleDeadlineData>(context)?;
            let deadline = JsObject::from_proto_and_data(proto, IdleDeadlineData { until: Instant::now() + IDLE_PERIOD });
            if let Err(err) = callback.call(&JsValue::undefined(), &[deadline.into()], context) {
                crate::errors::report_exception(&err, context);
            }
        }
        Ok(JsValue::undefined())
    });
    context.enqueue_job(Job::TimeoutJob(TimeoutJob::new(job, 0)));
    Ok(handle.into())
}

fn cancel_idle_callback(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if args.is_empty() {
        return Err(type_error("Failed to execute 'cancelIdleCallback' on 'Window': 1 argument required, but only 0 present."));
    }
    let handle = args[0].to_u32(context)?;
    window_state(context)?.borrow_mut().idle.remove(&handle);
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
fn interface(name: &str, parent: Option<(JsObject, JsObject)>, context: &mut Context) -> JsResult<JsObject> {
    let constructor: JsObject = FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(illegal_constructor))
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
    define(SVGElement.prototype, 'ownerSVGElement', { get: function () {
        svgElement(this);
        for (let p = apply(parentOf, this, []); p !== null; p = apply(parentOf, p, [])) {
            let ns;
            try { ns = apply(namespaceOf, p, []); } catch (x) { return null; }
            if (ns === SVG && apply(localNameOf, p, []) === 'svg') return p;
        }
        return null;
    }, enumerable: true, configurable: true });
    return SVGAnimatedString;
})"#;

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
        if let Some(existing) = existing {
            existing.set_prototype(Some(proto));
        }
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
