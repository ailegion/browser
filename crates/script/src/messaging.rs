//! Web messaging (HTML §9.3 and §9.4, roadmap 19d): `window.postMessage`,
//! `MessageChannel`, `MessagePort` and `MessageEvent`.
//!
//! A port is an object the collector owns whole: its listeners, the port
//! it is entangled with and the messages waiting in its port message
//! queue are traced with it, so a channel nobody holds goes away, and a
//! port keeps its entangled port alive as HTML asks. The only ports held
//! from outside the heap are the ones with a message to deliver (enabled,
//! queue not empty), which HTML says must not be collected.
//!
//! A message is serialized when it is posted (its transfers happen then)
//! and deserialized in the task that fires its event. The tasks are jobs
//! of the executor's task queue, due at once: each delivers the oldest
//! message any enabled port has (ports share one order, as HTML's
//! unshipped port message queue), or `window`'s oldest.
//!
//! Transferring a port makes the port it becomes at once: the new port
//! takes the old one's queue and its place in the channel and starts
//! disabled, and the old port is detached for good (nothing it posts
//! goes anywhere, as in Chrome and Firefox). A message already on its
//! way to the old port goes to the new one.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use boa_engine::class::{Class, ClassBuilder};
use boa_engine::job::{Job, NativeJob, TimeoutJob};
use boa_engine::object::builtins::JsArray;
use boa_engine::object::{FunctionObjectBuilder, IntegrityLevel};
use boa_engine::property::{Attribute, PropertyDescriptor};
use boa_engine::{Context, JsArgs, JsData, JsError, JsNativeError, JsObject, JsResult, JsString, JsSymbol, JsValue, NativeFunction, js_string};
use boa_gc::{Finalize, Trace};

use crate::dom::{dom, dom_exception, illegal_invocation};
use crate::events::{EventTargetRef, Listener};
use crate::history::{Transferred, deserialize_transferred, serialize_with_transfer, transfer_list};
use crate::{getter, host_state, js_str};

fn type_error(message: impl Into<String>) -> JsError {
    JsNativeError::typ().with_message(message.into()).into()
}

fn prototype<C: Class>(context: &mut Context) -> JsResult<JsObject> {
    context
        .get_global_class::<C>()
        .map(|c| c.prototype())
        .ok_or_else(|| JsNativeError::typ().with_message(format!("{} is not registered", C::NAME)).into())
}

/// The prototype a `new X()` object gets: `new.target`'s, or the class's.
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

// ----- state -----

/// A message in a port message queue.
#[derive(Debug, Clone, Trace, Finalize)]
struct PortMessage {
    /// Its place among all the messages posted to ports.
    #[unsafe_ignore_trace]
    seq: u64,
    message: Transferred,
}

/// A `MessagePort`.
#[derive(Trace, Finalize, JsData)]
pub(crate) struct PortData {
    /// Its number as an event target.
    #[unsafe_ignore_trace]
    pub(crate) id: u64,
    pub(crate) listeners: Vec<Listener>,
    /// The other port of its channel.
    entangled: Option<JsObject>,
    /// What it became when it was transferred.
    successor: Option<JsObject>,
    /// Closed or transferred.
    #[unsafe_ignore_trace]
    detached: bool,
    /// Its port message queue is enabled: started, never stopped again.
    #[unsafe_ignore_trace]
    enabled: bool,
    queue: VecDeque<PortMessage>,
}

/// Whom a `window.postMessage` is for.
enum TargetOrigin {
    /// `*`, or the sender's own origin (`/`): this window's.
    Any,
    Origin(url::Origin),
}

struct WindowMessage {
    message: Transferred,
    target: TargetOrigin,
    /// The sender's origin, serialized.
    origin: String,
}

#[derive(Default)]
struct Messaging {
    next_seq: u64,
    /// The enabled ports with a message waiting.
    ready: Vec<JsObject>,
    window: VecDeque<WindowMessage>,
}

type SharedMessaging = Rc<RefCell<Messaging>>;

fn messaging(context: &mut Context) -> JsResult<SharedMessaging> {
    context
        .get_data::<SharedMessaging>()
        .cloned()
        .ok_or_else(|| JsNativeError::error().with_message("no messaging").into())
}

/// Queue a task of the posted message kind.
fn queue_task(task: fn(&mut Context) -> JsResult<()>, context: &mut Context) {
    let job = NativeJob::new(move |context| {
        task(context)?;
        Ok(JsValue::undefined())
    });
    context.enqueue_job(Job::TimeoutJob(TimeoutJob::new(job, 0)));
}

// ----- ports -----

fn new_port(context: &mut Context) -> JsResult<JsObject> {
    let id = dom(context)?.borrow_mut().events.next_plain_id();
    let proto = prototype::<MessagePortClass>(context)?;
    Ok(JsObject::from_proto_and_data(
        proto,
        PortData {
            id,
            listeners: Vec::new(),
            entangled: None,
            successor: None,
            detached: false,
            enabled: false,
            queue: VecDeque::new(),
        },
    ))
}

fn this_port(this: &JsValue) -> JsResult<JsObject> {
    this.as_object().filter(|o| o.is::<PortData>()).ok_or_else(illegal_invocation)
}

fn is_port(value: &JsValue) -> bool {
    value.as_object().is_some_and(|o| o.is::<PortData>())
}

fn entangled_with(port: &JsObject) -> Option<JsObject> {
    port.downcast_ref::<PortData>().and_then(|p| p.entangled.clone())
}

fn set_entangled(port: &JsObject, other: Option<JsObject>) {
    if let Some(mut data) = port.downcast_mut::<PortData>() {
        data.entangled = other;
    }
}

/// HTML's entangle: each leaves the port it was entangled with, and the
/// two are a channel.
fn entangle(a: &JsObject, b: &JsObject) {
    for port in [a, b] {
        if let Some(old) = entangled_with(port) {
            set_entangled(&old, None);
            set_entangled(port, None);
        }
    }
    set_entangled(a, Some(b.clone()));
    set_entangled(b, Some(a.clone()));
}

/// The port a message for `port` goes to: itself, or what it became
/// when it was transferred.
fn final_port(port: &JsObject) -> JsObject {
    let mut at = port.clone();
    loop {
        let next = at.downcast_ref::<PortData>().and_then(|p| p.successor.clone());
        match next {
            Some(next) => at = next,
            None => return at,
        }
    }
}

/// Add a message to `target`'s port message queue; a task delivers it
/// when the queue is enabled.
fn enqueue(target: &JsObject, message: Transferred, context: &mut Context) -> JsResult<()> {
    let target = final_port(target);
    let shared = messaging(context)?;
    let enabled = {
        let mut state = shared.borrow_mut();
        let seq = state.next_seq;
        state.next_seq += 1;
        let Some(mut port) = target.downcast_mut::<PortData>() else { return Ok(()) };
        port.queue.push_back(PortMessage { seq, message });
        let enabled = port.enabled;
        drop(port);
        if enabled && !state.ready.contains(&target) {
            state.ready.push(target.clone());
        }
        enabled
    };
    if enabled {
        queue_task(deliver_port_message, context);
    }
    Ok(())
}

/// `start()`, and what setting `onmessage` does: enable the port message
/// queue; the messages waiting in it are delivered, each in its task.
pub(crate) fn start_port(port: &JsObject, context: &mut Context) -> JsResult<()> {
    let waiting = {
        let Some(mut data) = port.downcast_mut::<PortData>() else { return Ok(()) };
        if data.enabled {
            return Ok(());
        }
        data.enabled = true;
        data.queue.len()
    };
    if waiting > 0 {
        let shared = messaging(context)?;
        shared.borrow_mut().ready.push(port.clone());
        for _ in 0..waiting {
            queue_task(deliver_port_message, context);
        }
    }
    Ok(())
}

/// The task of a port message: the oldest message an enabled port has
/// is deserialized and fired at that port. Nothing when the message it
/// was queued for went elsewhere (its port was transferred, and waits
/// to be started again).
fn deliver_port_message(context: &mut Context) -> JsResult<()> {
    let shared = messaging(context)?;
    let next = {
        let mut state = shared.borrow_mut();
        let oldest = state
            .ready
            .iter()
            .enumerate()
            .filter_map(|(at, port)| {
                let data = port.downcast_ref::<PortData>()?;
                data.queue.front().map(|m| (m.seq, at))
            })
            .min();
        match oldest {
            Some((_, at)) => {
                let port = state.ready[at].clone();
                let (message, empty) = {
                    let mut data = port.downcast_mut::<PortData>().ok_or_else(illegal_invocation)?;
                    let message = data.queue.pop_front();
                    (message, data.queue.is_empty())
                };
                if empty {
                    state.ready.remove(at);
                }
                message.map(|m| (port, m.message.clone()))
            }
            None => None,
        }
    };
    let Some((port, message)) = next else { return Ok(()) };
    let id = port.downcast_ref::<PortData>().map(|p| p.id).ok_or_else(illegal_invocation)?;
    let event = match deserialize_transferred(&message, context) {
        Ok(data) => {
            let ports = ports_of(&message.moved, context)?;
            message_event("message", data, "", JsValue::null(), ports, context)?
        }
        Err(_) => {
            let ports = frozen(Vec::new(), context)?;
            message_event("messageerror", JsValue::null(), "", JsValue::null(), ports, context)?
        }
    };
    crate::events::dispatch(&event, EventTargetRef::Plain(id), Some(&port), context)?;
    Ok(())
}

/// A frozen array, as WebIDL's `FrozenArray`.
fn frozen(items: Vec<JsValue>, context: &mut Context) -> JsResult<JsValue> {
    let array = JsArray::from_iter(items, context);
    let object: JsObject = array.into();
    object.set_integrity_level(IntegrityLevel::Frozen, context)?;
    Ok(object.into())
}

/// The ports among what a message's transfers became, in their order.
fn ports_of(moved: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let mut ports = Vec::new();
    if let Some(list) = moved.as_object() {
        let length = list.get(js_string!("length"), context)?.to_length(context)?;
        for index in 0..length {
            let item = list.get(index, context)?;
            if is_port(&item) {
                ports.push(item);
            }
        }
    }
    frozen(ports, context)
}

/// The serializer's test for a transferable platform object.
pub(crate) fn clone_is_port(_: &JsValue, args: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(is_port(args.get_or_undefined(0)).into())
}

/// The serializer's transfer of a port: the port it becomes, with its
/// queue and its place in the channel, not started; null for a port
/// that is detached, which cannot be transferred.
pub(crate) fn clone_take_port(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let old = this_port(args.get_or_undefined(0))?;
    if old.downcast_ref::<PortData>().is_none_or(|p| p.detached) {
        return Ok(JsValue::null());
    }
    let new = new_port(context)?;
    let remote = {
        let mut data = old.downcast_mut::<PortData>().ok_or_else(illegal_invocation)?;
        data.detached = true;
        data.successor = Some(new.clone());
        let queue = std::mem::take(&mut data.queue);
        let remote = data.entangled.take();
        drop(data);
        if let Some(mut fresh) = new.downcast_mut::<PortData>() {
            fresh.queue = queue;
        }
        remote
    };
    if let Some(remote) = remote {
        set_entangled(&remote, Some(new.clone()));
        set_entangled(&new, Some(remote));
    }
    // Its messages wait in the new port until that one is started.
    messaging(context)?.borrow_mut().ready.retain(|p| p != &old);
    Ok(new.into())
}

/// The elements of a list `transfer_list` made.
fn list_items(list: &JsValue, context: &mut Context) -> JsResult<Vec<JsValue>> {
    let Some(list) = list.as_object() else { return Ok(Vec::new()) };
    let length = list.get(js_string!("length"), context)?.to_length(context)?;
    let mut items = Vec::with_capacity(length as usize);
    for index in 0..length {
        items.push(list.get(index, context)?);
    }
    Ok(items)
}

fn empty_list(context: &mut Context) -> JsValue {
    JsArray::from_iter(std::iter::empty::<JsValue>(), context).into()
}

/// The `transfer` member of a `StructuredSerializeOptions` dictionary.
fn transfer_member(options: &JsObject, what: &str, context: &mut Context) -> JsResult<JsValue> {
    let list = options.get(js_string!("transfer"), context)?;
    if list.is_undefined() { Ok(empty_list(context)) } else { transfer_list(&list, what, None, context) }
}

/// `postMessage(message, transfer)` and `postMessage(message, options)`.
fn port_post_message(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    const WHAT: &str = "Failed to execute 'postMessage' on 'MessagePort'";
    let port = this_port(this)?;
    if args.is_empty() {
        return Err(type_error(format!("{WHAT}: 1 argument required, but only 0 present.")));
    }
    // WebIDL's overload resolution on the second argument: nothing or
    // null is the dictionary, an iterable object the sequence, another
    // object the dictionary; nothing else converts.
    let second = args.get_or_undefined(1);
    let transfer = if second.is_null_or_undefined() {
        empty_list(context)
    } else if let Some(object) = second.as_object() {
        let method = object.get(JsSymbol::iterator(), context)?;
        if method.is_null_or_undefined() {
            transfer_member(&object, WHAT, context)?
        } else {
            transfer_list(second, WHAT, Some(method), context)?
        }
    } else {
        return Err(type_error(format!("{WHAT}: The provided value is not of type 'StructuredSerializeOptions'.")));
    };
    let items = list_items(&transfer, context)?;
    let is = |item: &JsValue, port: &JsObject| item.as_object().is_some_and(|o| &o == port);
    if items.iter().any(|item| is(item, &port)) {
        return Err(dom_exception("DataCloneError", &format!("{WHAT}: The transfer list contains the source port."), context));
    }
    let target = entangled_with(&port);
    // Posted to itself: the channel is lost, after the transfers.
    let doomed = target.as_ref().is_some_and(|t| items.iter().any(|item| is(item, t)));
    let message = serialize_with_transfer(args.get_or_undefined(0), Some(transfer), "postMessage' on 'MessagePort", context)?;
    if let Some(target) = target
        && !doomed
    {
        enqueue(&target, message, context)?;
    }
    Ok(JsValue::undefined())
}

fn port_start(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let port = this_port(this)?;
    start_port(&port, context)?;
    Ok(JsValue::undefined())
}

/// `close()`: the port is detached and its channel is no more. What
/// waits in its queue is still delivered.
fn port_close(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    let port = this_port(this)?;
    let other = {
        let mut data = port.downcast_mut::<PortData>().ok_or_else(illegal_invocation)?;
        data.detached = true;
        data.entangled.take()
    };
    if let Some(other) = other {
        set_entangled(&other, None);
    }
    Ok(JsValue::undefined())
}

#[derive(Debug, Trace, Finalize, JsData)]
struct MessagePortClass;

impl Class for MessagePortClass {
    const NAME: &'static str = "MessagePort";

    /// The operations and handlers are defined in `register`.
    fn init(_: &mut ClassBuilder<'_>) -> JsResult<()> {
        Ok(())
    }

    fn data_constructor(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<Self> {
        Err(type_error("Illegal constructor"))
    }

    fn construct(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsObject> {
        Err(type_error("Illegal constructor"))
    }
}

// ----- MessageChannel -----

#[derive(Trace, Finalize, JsData)]
struct ChannelData {
    port1: JsObject,
    port2: JsObject,
}

#[derive(Debug, Trace, Finalize, JsData)]
struct MessageChannelClass;

impl Class for MessageChannelClass {
    const NAME: &'static str = "MessageChannel";

    fn init(class: &mut ClassBuilder<'_>) -> JsResult<()> {
        for (index, name) in ["port1", "port2"].into_iter().enumerate() {
            let get = getter(class.context(), name, NativeFunction::from_copy_closure_with_captures(channel_port, index));
            class.accessor(JsString::from(name), Some(get), None, Attribute::ENUMERABLE | Attribute::CONFIGURABLE);
        }
        Ok(())
    }

    fn data_constructor(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<Self> {
        Err(type_error("Illegal constructor"))
    }

    fn construct(new_target: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsObject> {
        if new_target.is_undefined() {
            return Err(type_error("Failed to construct 'MessageChannel': Please use the 'new' operator"));
        }
        let proto = new_target_prototype::<Self>(new_target, context)?;
        let port1 = new_port(context)?;
        let port2 = new_port(context)?;
        entangle(&port1, &port2);
        Ok(JsObject::from_proto_and_data(proto, ChannelData { port1, port2 }))
    }
}

fn channel_port(this: &JsValue, _: &[JsValue], index: &usize, _: &mut Context) -> JsResult<JsValue> {
    let object = this.as_object().ok_or_else(illegal_invocation)?;
    let data = object.downcast_ref::<ChannelData>().ok_or_else(illegal_invocation)?;
    Ok(if *index == 0 { data.port1.clone() } else { data.port2.clone() }.into())
}

// ----- MessageEvent -----

/// What a `MessageEvent` keeps in its event's value slot.
#[derive(Trace, Finalize, JsData)]
struct MessageFields {
    data: JsValue,
    origin: JsValue,
    last_event_id: JsValue,
    source: JsValue,
    ports: JsValue,
}

fn fields_value(fields: MessageFields) -> JsValue {
    JsObject::from_proto_and_data(None, fields).into()
}

/// A trusted `message` or `messageerror` event.
fn message_event(kind: &str, data: JsValue, origin: &str, source: JsValue, ports: JsValue, context: &mut Context) -> JsResult<JsObject> {
    let fields = MessageFields { data, origin: js_str(origin), last_event_id: js_str(""), source, ports };
    let proto = prototype::<MessageEventClass>(context)?;
    crate::events::trusted_event_with_value(kind, proto, fields_value(fields), context)
}

/// WebIDL's `USVString`.
fn usv_string(value: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let text = value.to_string(context)?;
    Ok(js_str(&String::from_utf16_lossy(&text.to_vec())))
}

/// A `MessageEventSource?`: `window`, a port, or null.
fn event_source(value: &JsValue, what: &str, context: &mut Context) -> JsResult<JsValue> {
    if value.is_null_or_undefined() {
        return Ok(JsValue::null());
    }
    match value.as_object() {
        Some(o) if o == context.global_object() || o.is::<PortData>() => Ok(value.clone()),
        _ => Err(type_error(format!("{what}: The provided value is not of type '(MessagePort or ServiceWorker or Window)'."))),
    }
}

/// A `sequence<MessagePort>` as a frozen array.
fn event_ports(value: &JsValue, what: &str, context: &mut Context) -> JsResult<JsValue> {
    let list = transfer_list(value, what, None, context)?;
    let items = list_items(&list, context)?;
    if !items.iter().all(is_port) {
        return Err(type_error(format!("{what}: The provided value is not of type 'MessagePort'.")));
    }
    frozen(items, context)
}

#[derive(Debug, Trace, Finalize, JsData)]
struct MessageEventClass;

impl Class for MessageEventClass {
    const NAME: &'static str = "MessageEvent";
    const LENGTH: usize = 1;

    fn init(class: &mut ClassBuilder<'_>) -> JsResult<()> {
        for (index, name) in ["data", "origin", "lastEventId", "source", "ports"].into_iter().enumerate() {
            let get = getter(class.context(), name, NativeFunction::from_copy_closure_with_captures(message_field, index));
            class.accessor(JsString::from(name), Some(get), None, Attribute::ENUMERABLE | Attribute::CONFIGURABLE);
        }
        Ok(())
    }

    fn data_constructor(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<Self> {
        Err(type_error("Illegal constructor"))
    }

    fn construct(new_target: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsObject> {
        const WHAT: &str = "Failed to construct 'MessageEvent'";
        if new_target.is_undefined() {
            return Err(type_error(format!("{WHAT}: Please use the 'new' operator")));
        }
        if args.is_empty() {
            return Err(type_error(format!("{WHAT}: 1 argument required, but only 0 present.")));
        }
        let proto = new_target_prototype::<Self>(new_target, context)?;
        let init = args.get_or_undefined(1).clone();
        // The dictionary's own members, in WebIDL's order (by name).
        let members = move |context: &mut Context| -> JsResult<JsValue> {
            let mut fields = MessageFields {
                data: JsValue::null(),
                origin: js_str(""),
                last_event_id: js_str(""),
                source: JsValue::null(),
                ports: JsValue::undefined(),
            };
            if let Some(init) = init.as_object() {
                let data = init.get(js_string!("data"), context)?;
                if !data.is_undefined() {
                    fields.data = data;
                }
                let id = init.get(js_string!("lastEventId"), context)?;
                if !id.is_undefined() {
                    fields.last_event_id = id.to_string(context)?.into();
                }
                let origin = init.get(js_string!("origin"), context)?;
                if !origin.is_undefined() {
                    fields.origin = usv_string(&origin, context)?;
                }
                let ports = init.get(js_string!("ports"), context)?;
                if !ports.is_undefined() {
                    fields.ports = event_ports(&ports, WHAT, context)?;
                }
                let source = init.get(js_string!("source"), context)?;
                fields.source = event_source(&source, WHAT, context)?;
            } else if !init.is_null_or_undefined() {
                return Err(type_error(format!("{WHAT}: The provided value is not of type 'MessageEventInit'.")));
            }
            if fields.ports.is_undefined() {
                fields.ports = frozen(Vec::new(), context)?;
            }
            Ok(fields_value(fields))
        };
        crate::events::constructed_event_with(args, proto, members, context)
    }
}

fn message_field(this: &JsValue, _: &[JsValue], index: &usize, _: &mut Context) -> JsResult<JsValue> {
    let slot = crate::events::event_value(this).ok_or_else(illegal_invocation)?;
    let slot = slot.as_object().ok_or_else(illegal_invocation)?;
    let fields = slot.downcast_ref::<MessageFields>().ok_or_else(illegal_invocation)?;
    Ok(match index {
        0 => fields.data.clone(),
        1 => fields.origin.clone(),
        2 => fields.last_event_id.clone(),
        3 => fields.source.clone(),
        _ => fields.ports.clone(),
    })
}

/// `initMessageEvent(type, bubbles, cancelable, data, origin,
/// lastEventId, source, ports)`.
fn init_message_event(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    const WHAT: &str = "Failed to execute 'initMessageEvent' on 'MessageEvent'";
    let event = this.as_object().ok_or_else(illegal_invocation)?;
    let is_message_event = crate::events::event_value(this)
        .and_then(|slot| slot.as_object())
        .is_some_and(|slot| slot.is::<MessageFields>());
    if !is_message_event {
        return Err(illegal_invocation());
    }
    if args.is_empty() {
        return Err(type_error(format!("{WHAT}: 1 argument required, but only 0 present.")));
    }
    let kind = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    let bubbles = args.get_or_undefined(1).to_boolean();
    let cancelable = args.get_or_undefined(2).to_boolean();
    let data = match args.get(3) {
        Some(value) if !value.is_undefined() => value.clone(),
        _ => JsValue::null(),
    };
    let text = |index: usize, usv: bool, context: &mut Context| -> JsResult<JsValue> {
        match args.get(index) {
            Some(value) if !value.is_undefined() => {
                if usv {
                    usv_string(value, context)
                } else {
                    Ok(value.to_string(context)?.into())
                }
            }
            _ => Ok(js_str("")),
        }
    };
    let origin = text(4, true, context)?;
    let last_event_id = text(5, false, context)?;
    let source = event_source(args.get_or_undefined(6), WHAT, context)?;
    let ports = match args.get(7) {
        Some(value) if !value.is_undefined() => event_ports(value, WHAT, context)?,
        _ => frozen(Vec::new(), context)?,
    };
    let fields = MessageFields { data, origin, last_event_id, source, ports };
    crate::events::init_event_with_value(&event, kind, bubbles, cancelable, fields_value(fields))?;
    Ok(JsValue::undefined())
}

// ----- window.postMessage -----

/// `postMessage(message, targetOrigin, transfer)` and
/// `postMessage(message, options)` on `window`.
fn window_post_message(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    const WHAT: &str = "Failed to execute 'postMessage' on 'Window'";
    if !this.is_null_or_undefined() && this.as_object().is_none_or(|o| o != context.global_object()) {
        return Err(illegal_invocation());
    }
    if args.is_empty() {
        return Err(type_error(format!("{WHAT}: 1 argument required, but only 0 present.")));
    }
    // WebIDL's overload resolution: three arguments are the origin and
    // the transfer list; with two, an object, null or nothing is the
    // options dictionary and anything else the origin.
    let second = args.get_or_undefined(1);
    let (target_origin, transfer) = if args.len() >= 3 || !(second.is_null_or_undefined() || second.is_object()) {
        let origin = usv_string(second, context)?;
        let third = args.get_or_undefined(2);
        let transfer = if third.is_undefined() { empty_list(context) } else { transfer_list(third, WHAT, None, context)? };
        (origin, transfer)
    } else if let Some(options) = second.as_object() {
        // The inherited dictionary's member first.
        let transfer = transfer_member(&options, WHAT, context)?;
        let origin = options.get(js_string!("targetOrigin"), context)?;
        let origin = if origin.is_undefined() { js_str("/") } else { usv_string(&origin, context)? };
        (origin, transfer)
    } else {
        (js_str("/"), empty_list(context))
    };
    let target_origin = target_origin.to_string(context)?.to_std_string_escaped();
    let host = host_state(context)?;
    let own = crate::current_url(&host.borrow().info).origin();
    let target = match target_origin.as_str() {
        "*" | "/" => TargetOrigin::Any,
        text => match url::Url::parse(text) {
            Ok(url) => TargetOrigin::Origin(url.origin()),
            Err(_) => {
                return Err(dom_exception(
                    "SyntaxError",
                    &format!("{WHAT}: Invalid target origin '{text}' in a call to 'postMessage'."),
                    context,
                ));
            }
        },
    };
    let message = serialize_with_transfer(args.get_or_undefined(0), Some(transfer), "postMessage' on 'Window", context)?;
    messaging(context)?.borrow_mut().window.push_back(WindowMessage { message, target, origin: own.ascii_serialization() });
    queue_task(deliver_window_message, context);
    Ok(JsValue::undefined())
}

/// The task of a `window.postMessage`: dropped when the document's
/// origin is not the one it was for, else fired at `window`.
fn deliver_window_message(context: &mut Context) -> JsResult<()> {
    let next = messaging(context)?.borrow_mut().window.pop_front();
    let Some(next) = next else { return Ok(()) };
    if let TargetOrigin::Origin(wanted) = &next.target {
        let host = host_state(context)?;
        let own = crate::current_url(&host.borrow().info).origin();
        if own != *wanted {
            return Ok(());
        }
    }
    let source: JsValue = context.global_object().into();
    let event = match deserialize_transferred(&next.message, context) {
        Ok(data) => {
            let ports = ports_of(&next.message.moved, context)?;
            message_event("message", data, &next.origin, source, ports, context)?
        }
        Err(_) => {
            let ports = frozen(Vec::new(), context)?;
            message_event("messageerror", JsValue::null(), &next.origin, source, ports, context)?
        }
    };
    crate::events::dispatch(&event, EventTargetRef::Window, None, context)?;
    Ok(())
}

// ----- registration -----

type Operation = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;

/// Define WebIDL operations: enumerable, as on any interface.
fn define_operations(
    object: &JsObject,
    operations: &[(&str, usize, Operation)],
    context: &mut Context,
) -> JsResult<()> {
    for &(name, length, f) in operations {
        let function = FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(f))
            .name(JsString::from(name))
            .length(length)
            .build();
        object.define_property_or_throw(
            JsString::from(name),
            PropertyDescriptor::builder().value(function).writable(true).enumerable(true).configurable(true),
            context,
        )?;
    }
    Ok(())
}

/// Register the messaging classes, `window.postMessage` and the
/// `onmessage` and `onmessageerror` handlers of ports, `window`, `body`
/// and `frameset`. After the events, the elements and the serializer.
pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    let shared: SharedMessaging = Rc::new(RefCell::new(Messaging::default()));
    context.insert_data(shared);
    context.register_global_class::<MessagePortClass>()?;
    context.register_global_class::<MessageChannelClass>()?;
    context.register_global_class::<MessageEventClass>()?;
    crate::events::inherit::<MessagePortClass, crate::events::EventTargetClass>(context);
    crate::events::inherit::<MessageEventClass, crate::events::EventData>(context);
    const HANDLERS: &[&str] = &["onmessage", "onmessageerror"];
    let port = prototype::<MessagePortClass>(context)?;
    crate::elements::tag(&port, "MessagePort", context)?;
    define_operations(&port, &[("postMessage", 1, port_post_message), ("start", 0, port_start), ("close", 0, port_close)], context)?;
    crate::events::add_handler_properties(&port, HANDLERS, context)?;
    let channel = prototype::<MessageChannelClass>(context)?;
    crate::elements::tag(&channel, "MessageChannel", context)?;
    let event = prototype::<MessageEventClass>(context)?;
    crate::elements::tag(&event, "MessageEvent", context)?;
    define_operations(&event, &[("initMessageEvent", 1, init_message_event)], context)?;
    let global = context.global_object();
    define_operations(&global, &[("postMessage", 1, window_post_message)], context)?;
    crate::events::add_window_handlers(HANDLERS, context)?;
    Ok(())
}
