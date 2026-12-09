//! Errors as the page sees them (roadmap 19d): `DOMException`, HTML's
//! "report an exception" (an `ErrorEvent` named `error` at `window`,
//! then the console unless a listener cancelled it), the
//! `unhandledrejection` and `rejectionhandled` events with
//! `PromiseRejectionEvent`, and `reportError`.

use std::cell::RefCell;
use std::rc::Rc;

use boa_engine::class::{Class, ClassBuilder};
use boa_engine::property::{Attribute, PropertyDescriptor};
use boa_engine::{Context, JsArgs, JsData, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, js_string};
use boa_gc::{Finalize, Trace};

use crate::dom::{dom, illegal_invocation};
use crate::events::EventTargetRef;
use crate::{getter, js_str};

fn type_error(message: impl Into<String>) -> JsError {
    JsNativeError::typ().with_message(message.into()).into()
}

fn prototype<C: Class>(context: &mut Context) -> JsResult<JsObject> {
    context
        .get_global_class::<C>()
        .map(|c| c.prototype())
        .ok_or_else(|| JsNativeError::typ().with_message(format!("{} is not registered", C::NAME)).into())
}

fn new_target_prototype<C: Class>(new_target: &JsValue, context: &mut Context) -> JsResult<JsObject> {
    let own = match new_target.as_object() {
        Some(o) => o.get(js_string!("prototype"), context)?.as_object(),
        None => None,
    };
    match own {
        Some(p) => Ok(p),
        None => prototype::<C>(context),
    }
}

// ----- DOMException -----

/// WebIDL's error names with a legacy code, and the constants.
const CODES: &[(&str, &str, i32)] = &[
    ("IndexSizeError", "INDEX_SIZE_ERR", 1),
    ("", "DOMSTRING_SIZE_ERR", 2),
    ("HierarchyRequestError", "HIERARCHY_REQUEST_ERR", 3),
    ("WrongDocumentError", "WRONG_DOCUMENT_ERR", 4),
    ("InvalidCharacterError", "INVALID_CHARACTER_ERR", 5),
    ("", "NO_DATA_ALLOWED_ERR", 6),
    ("NoModificationAllowedError", "NO_MODIFICATION_ALLOWED_ERR", 7),
    ("NotFoundError", "NOT_FOUND_ERR", 8),
    ("NotSupportedError", "NOT_SUPPORTED_ERR", 9),
    ("InUseAttributeError", "INUSE_ATTRIBUTE_ERR", 10),
    ("InvalidStateError", "INVALID_STATE_ERR", 11),
    ("SyntaxError", "SYNTAX_ERR", 12),
    ("InvalidModificationError", "INVALID_MODIFICATION_ERR", 13),
    ("NamespaceError", "NAMESPACE_ERR", 14),
    ("InvalidAccessError", "INVALID_ACCESS_ERR", 15),
    ("", "VALIDATION_ERR", 16),
    ("TypeMismatchError", "TYPE_MISMATCH_ERR", 17),
    ("SecurityError", "SECURITY_ERR", 18),
    ("NetworkError", "NETWORK_ERR", 19),
    ("AbortError", "ABORT_ERR", 20),
    ("URLMismatchError", "URL_MISMATCH_ERR", 21),
    ("QuotaExceededError", "QUOTA_EXCEEDED_ERR", 22),
    ("TimeoutError", "TIMEOUT_ERR", 23),
    ("InvalidNodeTypeError", "INVALID_NODE_TYPE_ERR", 24),
    ("DataCloneError", "DATA_CLONE_ERR", 25),
];

#[derive(Debug, Trace, Finalize, JsData)]
pub(crate) struct DomExceptionData {
    #[unsafe_ignore_trace]
    name: String,
    #[unsafe_ignore_trace]
    message: String,
}

impl Class for DomExceptionData {
    const NAME: &'static str = "DOMException";

    fn init(class: &mut ClassBuilder<'_>) -> JsResult<()> {
        for (index, name) in ["name", "message", "code"].into_iter().enumerate() {
            let get = getter(class.context(), name, NativeFunction::from_copy_closure_with_captures(exception_field, index));
            class.accessor(JsString::from(name), Some(get), None, Attribute::ENUMERABLE | Attribute::CONFIGURABLE);
        }
        for &(_, constant, code) in CODES {
            class.property(JsString::from(constant), code, Attribute::ENUMERABLE);
            class.static_property(JsString::from(constant), code, Attribute::ENUMERABLE);
        }
        Ok(())
    }

    fn data_constructor(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<Self> {
        Err(type_error("Illegal constructor"))
    }

    fn construct(new_target: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsObject> {
        if new_target.is_undefined() {
            return Err(type_error("Failed to construct 'DOMException': Please use the 'new' operator"));
        }
        let text = |index: usize, default: &str, context: &mut Context| -> JsResult<String> {
            match args.get(index) {
                Some(value) if !value.is_undefined() => Ok(value.to_string(context)?.to_std_string_escaped()),
                _ => Ok(default.to_owned()),
            }
        };
        let message = text(0, "", context)?;
        let name = text(1, "Error", context)?;
        let proto = new_target_prototype::<Self>(new_target, context)?;
        make_exception(proto, name, message, context)
    }
}

fn make_exception(proto: JsObject, name: String, message: String, context: &mut Context) -> JsResult<JsObject> {
    let stack = if message.is_empty() { name.clone() } else { format!("{name}: {message}") };
    let object = JsObject::from_proto_and_data(proto, DomExceptionData { name, message });
    object.define_property_or_throw(
        js_string!("stack"),
        PropertyDescriptor::builder().value(js_str(&stack)).writable(true).enumerable(false).configurable(true),
        context,
    )?;
    Ok(object)
}

/// A `DOMException` named `name`, as the platform throws them. None
/// before the class is registered.
pub(crate) fn new_dom_exception(name: &str, message: &str, context: &mut Context) -> Option<JsObject> {
    let proto = context.get_global_class::<DomExceptionData>()?.prototype();
    make_exception(proto, name.to_owned(), message.to_owned(), context).ok()
}

fn exception_field(this: &JsValue, _: &[JsValue], index: &usize, _: &mut Context) -> JsResult<JsValue> {
    let object = this.as_object().ok_or_else(illegal_invocation)?;
    let data = object.downcast_ref::<DomExceptionData>().ok_or_else(illegal_invocation)?;
    Ok(match index {
        0 => js_str(&data.name),
        1 => js_str(&data.message),
        _ => CODES.iter().find(|(name, _, _)| *name == data.name).map_or(0, |c| c.2).into(),
    })
}

/// For the structured clone: a `DOMException`'s name and message, or
/// null for anything else.
pub(crate) fn clone_exception_out(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let parts = args
        .get_or_undefined(0)
        .as_object()
        .and_then(|o| o.downcast_ref::<DomExceptionData>().map(|d| (d.name.clone(), d.message.clone())));
    Ok(match parts {
        Some((name, message)) => boa_engine::object::builtins::JsArray::from_iter([js_str(&name), js_str(&message)], context).into(),
        None => JsValue::null(),
    })
}

/// For the structured clone: the `DOMException` a serialized one becomes.
pub(crate) fn clone_exception_in(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    let message = args.get_or_undefined(1).to_string(context)?.to_std_string_escaped();
    Ok(new_dom_exception(&name, &message, context).map_or(JsValue::undefined(), JsValue::from))
}

/// An error as the console words it: the engine's text, and for a
/// `DOMException` its name and message.
pub(crate) fn describe(err: &JsError) -> String {
    if let Some(object) = err.as_opaque().and_then(JsValue::as_object)
        && let Some(data) = object.downcast_ref::<DomExceptionData>()
    {
        return if data.message.is_empty() { data.name.clone() } else { format!("{}: {}", data.name, data.message) };
    }
    err.to_string()
}

// ----- reporting -----

#[derive(Default)]
struct ErrorState {
    /// An `error` event is being fired: what its listeners throw goes
    /// to the console only (HTML's "in error reporting mode").
    reporting: bool,
}

type SharedErrors = Rc<RefCell<ErrorState>>;

/// `file:line:column` at the end of a stack frame's location.
fn location(source: Option<&str>) -> (String, u32, u32) {
    let Some(source) = source else { return (String::new(), 0, 0) };
    let mut parts = source.rsplitn(3, ':');
    let (column, line, file) = (parts.next(), parts.next(), parts.next());
    match (file, line.and_then(|l| l.trim().parse().ok()), column.and_then(|c| c.trim().parse().ok())) {
        (Some(file), Some(line), Some(column)) => (file.trim().trim_end_matches(" at").trim().to_owned(), line, column),
        _ => (source.to_owned(), 0, 0),
    }
}

/// Fire `error` at `window` for an uncaught exception. Returns whether a
/// listener handled it (cancelled the event), so nothing is logged.
pub(crate) fn fire_error_event(err: &JsError, context: &mut Context) -> bool {
    let Some(shared) = context.get_data::<SharedErrors>().cloned() else { return false };
    if std::mem::replace(&mut shared.borrow_mut().reporting, true) {
        return false;
    }
    let handled = (|| -> JsResult<bool> {
        let text = describe(err);
        let (file, line, column) = location(crate::first_frame(&text).as_deref());
        // The message is the thrown value as a string (an error's name
        // and message), not the engine's text with its position.
        let error = err.clone().into_opaque(context)?;
        let shown = match error.to_string(context) {
            Ok(shown) => shown.to_std_string_escaped(),
            Err(_) => text.lines().next().unwrap_or("").to_owned(),
        };
        let message = format!("Uncaught {shown}");
        let file = if file == "unknown" { String::new() } else { file };
        let fields = ErrorFields {
            message: js_str(&message),
            filename: js_str(&file),
            lineno: line.into(),
            colno: column.into(),
            error,
        };
        let proto = prototype::<ErrorEventClass>(context)?;
        let value = JsObject::from_proto_and_data(None, fields).into();
        let event = crate::events::trusted_event_with_value_flags("error", false, true, proto, value, context)?;
        Ok(!crate::events::dispatch(&event, EventTargetRef::Window, None, context)?)
    })()
    .unwrap_or(false);
    shared.borrow_mut().reporting = false;
    handled
}

/// HTML's "report an exception": the `error` event, then the console
/// line (collected with the other errors of the task) unless handled.
pub(crate) fn report_exception(err: &JsError, context: &mut Context) {
    if fire_error_event(err, context) {
        return;
    }
    if let Ok(shared) = dom(context) {
        shared.borrow_mut().events.errors.push(format!("Uncaught {}", describe(err)));
    }
}

/// `reportError(e)`.
fn report_error(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if args.is_empty() {
        return Err(type_error("Failed to execute 'reportError' on 'Window': 1 argument required, but only 0 present."));
    }
    report_exception(&JsError::from_opaque(args[0].clone()), context);
    Ok(JsValue::undefined())
}

// ----- ErrorEvent -----

#[derive(Trace, Finalize, JsData)]
struct ErrorFields {
    message: JsValue,
    filename: JsValue,
    lineno: JsValue,
    colno: JsValue,
    error: JsValue,
}

/// What `window.onerror` is called with for an `ErrorEvent`: the
/// message, the file, the line, the column and the error.
pub(crate) fn onerror_arguments(event: &JsObject) -> Option<Vec<JsValue>> {
    let slot = crate::events::event_value(&event.clone().into())?.as_object()?;
    let fields = slot.downcast_ref::<ErrorFields>()?;
    Some(vec![fields.message.clone(), fields.filename.clone(), fields.lineno.clone(), fields.colno.clone(), fields.error.clone()])
}

#[derive(Debug, Trace, Finalize, JsData)]
struct ErrorEventClass;

impl Class for ErrorEventClass {
    const NAME: &'static str = "ErrorEvent";
    const LENGTH: usize = 1;

    fn init(class: &mut ClassBuilder<'_>) -> JsResult<()> {
        for (index, name) in ["message", "filename", "lineno", "colno", "error"].into_iter().enumerate() {
            let get = getter(class.context(), name, NativeFunction::from_copy_closure_with_captures(error_field, index));
            class.accessor(JsString::from(name), Some(get), None, Attribute::ENUMERABLE | Attribute::CONFIGURABLE);
        }
        Ok(())
    }

    fn data_constructor(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<Self> {
        Err(type_error("Illegal constructor"))
    }

    fn construct(new_target: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsObject> {
        const WHAT: &str = "Failed to construct 'ErrorEvent'";
        if new_target.is_undefined() {
            return Err(type_error(format!("{WHAT}: Please use the 'new' operator")));
        }
        if args.is_empty() {
            return Err(type_error(format!("{WHAT}: 1 argument required, but only 0 present.")));
        }
        let proto = new_target_prototype::<Self>(new_target, context)?;
        let init = args.get_or_undefined(1).clone();
        let members = move |context: &mut Context| -> JsResult<JsValue> {
            let mut fields = ErrorFields {
                message: js_str(""),
                filename: js_str(""),
                lineno: 0.into(),
                colno: 0.into(),
                error: JsValue::undefined(),
            };
            if let Some(init) = init.as_object() {
                // The dictionary's members in WebIDL's order (by name).
                let colno = init.get(js_string!("colno"), context)?;
                if !colno.is_undefined() {
                    fields.colno = colno.to_u32(context)?.into();
                }
                fields.error = init.get(js_string!("error"), context)?;
                let filename = init.get(js_string!("filename"), context)?;
                if !filename.is_undefined() {
                    fields.filename = filename.to_string(context)?.into();
                }
                let lineno = init.get(js_string!("lineno"), context)?;
                if !lineno.is_undefined() {
                    fields.lineno = lineno.to_u32(context)?.into();
                }
                let message = init.get(js_string!("message"), context)?;
                if !message.is_undefined() {
                    fields.message = message.to_string(context)?.into();
                }
            } else if !init.is_null_or_undefined() {
                return Err(type_error(format!("{WHAT}: The provided value is not of type 'ErrorEventInit'.")));
            }
            Ok(JsObject::from_proto_and_data(None, fields).into())
        };
        crate::events::constructed_event_with(args, proto, members, context)
    }
}

fn error_field(this: &JsValue, _: &[JsValue], index: &usize, _: &mut Context) -> JsResult<JsValue> {
    let slot = crate::events::event_value(this).and_then(|v| v.as_object()).ok_or_else(illegal_invocation)?;
    let fields = slot.downcast_ref::<ErrorFields>().ok_or_else(illegal_invocation)?;
    Ok(match index {
        0 => fields.message.clone(),
        1 => fields.filename.clone(),
        2 => fields.lineno.clone(),
        3 => fields.colno.clone(),
        _ => fields.error.clone(),
    })
}

// ----- PromiseRejectionEvent -----

#[derive(Trace, Finalize, JsData)]
struct RejectionFields {
    promise: JsValue,
    reason: JsValue,
}

#[derive(Debug, Trace, Finalize, JsData)]
struct PromiseRejectionEventClass;

impl Class for PromiseRejectionEventClass {
    const NAME: &'static str = "PromiseRejectionEvent";
    const LENGTH: usize = 2;

    fn init(class: &mut ClassBuilder<'_>) -> JsResult<()> {
        for (index, name) in ["promise", "reason"].into_iter().enumerate() {
            let get = getter(class.context(), name, NativeFunction::from_copy_closure_with_captures(rejection_field, index));
            class.accessor(JsString::from(name), Some(get), None, Attribute::ENUMERABLE | Attribute::CONFIGURABLE);
        }
        Ok(())
    }

    fn data_constructor(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<Self> {
        Err(type_error("Illegal constructor"))
    }

    fn construct(new_target: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsObject> {
        const WHAT: &str = "Failed to construct 'PromiseRejectionEvent'";
        if new_target.is_undefined() {
            return Err(type_error(format!("{WHAT}: Please use the 'new' operator")));
        }
        if args.len() < 2 {
            return Err(type_error(format!("{WHAT}: 2 arguments required, but only {} present.", args.len())));
        }
        let proto = new_target_prototype::<Self>(new_target, context)?;
        let init = args.get_or_undefined(1).clone();
        let members = move |context: &mut Context| -> JsResult<JsValue> {
            let Some(init) = init.as_object() else {
                return Err(type_error(format!("{WHAT}: The provided value is not of type 'PromiseRejectionEventInit'.")));
            };
            let promise = init.get(js_string!("promise"), context)?;
            if !promise.is_object() {
                return Err(type_error(format!("{WHAT}: Failed to read the 'promise' property from 'PromiseRejectionEventInit': Required member is not an object.")));
            }
            let reason = init.get(js_string!("reason"), context)?;
            Ok(JsObject::from_proto_and_data(None, RejectionFields { promise, reason }).into())
        };
        crate::events::constructed_event_with(args, proto, members, context)
    }
}

fn rejection_field(this: &JsValue, _: &[JsValue], index: &usize, _: &mut Context) -> JsResult<JsValue> {
    let slot = crate::events::event_value(this).and_then(|v| v.as_object()).ok_or_else(illegal_invocation)?;
    let fields = slot.downcast_ref::<RejectionFields>().ok_or_else(illegal_invocation)?;
    Ok(if *index == 0 { fields.promise.clone() } else { fields.reason.clone() })
}

/// Fire `unhandledrejection` (cancelable) or `rejectionhandled` at
/// `window`. Returns whether a listener cancelled it.
pub(crate) fn fire_rejection_event(kind: &str, promise: &JsObject, reason: &JsValue, context: &mut Context) -> bool {
    (|| -> JsResult<bool> {
        let proto = prototype::<PromiseRejectionEventClass>(context)?;
        let fields = RejectionFields { promise: promise.clone().into(), reason: reason.clone() };
        let value = JsObject::from_proto_and_data(None, fields).into();
        let event = crate::events::trusted_event_with_value_flags(kind, false, kind == "unhandledrejection", proto, value, context)?;
        Ok(!crate::events::dispatch(&event, EventTargetRef::Window, None, context)?)
    })()
    .unwrap_or(false)
}

/// Register `DOMException`; before anything that throws one.
pub(crate) fn register_exception(context: &mut Context) -> JsResult<()> {
    context.register_global_class::<DomExceptionData>()?;
    let proto = prototype::<DomExceptionData>(context)?;
    let error = context.intrinsics().constructors().error().prototype();
    proto.set_prototype(Some(error));
    crate::elements::tag(&proto, "DOMException", context)?;
    Ok(())
}

/// Register the events and `reportError`; after the event classes.
pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    let shared: SharedErrors = Rc::new(RefCell::new(ErrorState::default()));
    context.insert_data(shared);
    context.register_global_class::<ErrorEventClass>()?;
    context.register_global_class::<PromiseRejectionEventClass>()?;
    crate::events::inherit::<ErrorEventClass, crate::events::EventData>(context);
    crate::events::inherit::<PromiseRejectionEventClass, crate::events::EventData>(context);
    for (proto, name) in [(prototype::<ErrorEventClass>(context)?, "ErrorEvent"), (prototype::<PromiseRejectionEventClass>(context)?, "PromiseRejectionEvent")] {
        crate::elements::tag(&proto, name, context)?;
    }
    let function = boa_engine::object::FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(report_error))
        .name(js_string!("reportError"))
        .length(1)
        .build();
    let global = context.global_object();
    global.define_property_or_throw(
        js_string!("reportError"),
        PropertyDescriptor::builder().value(function).writable(true).enumerable(true).configurable(true),
        context,
    )?;
    crate::events::add_window_handlers(&["onunhandledrejection", "onrejectionhandled"], context)?;
    Ok(())
}
