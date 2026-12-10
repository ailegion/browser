//! Smaller members of the platform that pages read at start:
//! - `CharacterData`'s editing methods, `Text.splitText` and `wholeText`
//!   (DOM §4.10, §4.11);
//! - `ProcessingInstruction` and `CDATASection` with
//!   `createProcessingInstruction` and `createCDATASection` (DOM §4.5);
//! - `document.images`, `embeds`, `plugins`, `links`, `scripts`,
//!   `anchors` (HTML §3.1.7);
//! - `document.visibilityState` and `hidden` (HTML §6.2);
//! - `performance.timing` and `performance.navigation` (Navigation
//!   Timing Level 1, which pages still read).

use boa_engine::{
    Context, JsArgs, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, Source, js_string, object::FunctionObjectBuilder,
    property::PropertyDescriptor,
};
use browser_dom::{NodeId, NodeKind};

use crate::dom::{CollectionKind, DomNode, collection_proxy, dom, dom_exception, illegal_invocation, node_of, wrap};

const SOURCE: &str = r#"(function (DOMException, markSplice) {
    'use strict';
    const TE = TypeError, apply = Reflect.apply;
    const desc = (proto, name) => Object.getOwnPropertyDescriptor(proto, name);
    const C = CharacterData.prototype, N = Node.prototype;
    const dataGet = desc(C, 'data').get, dataSet = desc(C, 'data').set;
    const typeGet = desc(N, 'nodeType').get, parentGet = desc(N, 'parentNode').get, nextGet = desc(N, 'nextSibling').get, prevGet = desc(N, 'previousSibling').get;
    const ownerGet = desc(N, 'ownerDocument').get, insertBefore = N.insertBefore, createTextNode = Document.prototype.createTextNode;
    const out = [];
    const get = (i, name, f) => out.push([i, name, f, undefined, undefined, 0, false]);
    const method = (i, name, length, f) => out.push([i, name, undefined, undefined, f, length, false]);
    const need = (n, given, what) => { if (given < n) throw new TE("Failed to execute " + what + ": " + n + " argument" + (n === 1 ? '' : 's') + " required, but only " + given + " present."); };
    const CD = 'CharacterData';
    function replace(node, offset, count, data, what) {
        const old = apply(dataGet, node, []);
        offset >>>= 0; count >>>= 0;
        if (offset > old.length) throw new DOMException("Failed to execute " + what + ": The offset " + offset + " is greater than the node's length (" + old.length + ").", 'IndexSizeError');
        if (offset + count > old.length) count = old.length - offset;
        markSplice(offset, count);
        apply(dataSet, node, [old.slice(0, offset) + data + old.slice(offset + count)]);
    }
    method(CD, 'substringData', 2, function (offset, count) {
        const data = apply(dataGet, this, []);
        need(2, arguments.length, "'substringData' on 'CharacterData'");
        offset >>>= 0; count >>>= 0;
        if (offset > data.length) throw new DOMException("Failed to execute 'substringData' on 'CharacterData': The offset " + offset + " is greater than the node's length (" + data.length + ").", 'IndexSizeError');
        return data.slice(offset, offset + count);
    });
    method(CD, 'appendData', 1, function (data) {
        const old = apply(dataGet, this, []);
        need(1, arguments.length, "'appendData' on 'CharacterData'");
        markSplice(old.length, 0);
        apply(dataSet, this, [old + String(data)]);
    });
    method(CD, 'insertData', 2, function (offset, data) {
        apply(dataGet, this, []);
        need(2, arguments.length, "'insertData' on 'CharacterData'");
        replace(this, offset, 0, String(data), "'insertData' on 'CharacterData'");
    });
    method(CD, 'deleteData', 2, function (offset, count) {
        apply(dataGet, this, []);
        need(2, arguments.length, "'deleteData' on 'CharacterData'");
        replace(this, offset, count, '', "'deleteData' on 'CharacterData'");
    });
    method(CD, 'replaceData', 3, function (offset, count, data) {
        apply(dataGet, this, []);
        need(3, arguments.length, "'replaceData' on 'CharacterData'");
        replace(this, offset, count, String(data), "'replaceData' on 'CharacterData'");
    });
    const isText = n => { const t = apply(typeGet, n, []); return t === 3 || t === 4; };
    method('Text', 'splitText', 1, function (offset) {
        if (!isText(this)) throw new TE('Illegal invocation');
        need(1, arguments.length, "'splitText' on 'Text'");
        const data = apply(dataGet, this, []);
        offset >>>= 0;
        if (offset > data.length) throw new DOMException("Failed to execute 'splitText' on 'Text': The offset " + offset + " is larger than the Text node's length.", 'IndexSizeError');
        const node = apply(createTextNode, apply(ownerGet, this, []), [data.slice(offset)]);
        const parent = apply(parentGet, this, []);
        if (parent !== null) apply(insertBefore, parent, [node, apply(nextGet, this, [])]);
        markSplice(offset, data.length - offset);
        apply(dataSet, this, [data.slice(0, offset)]);
        return node;
    });
    get('Text', 'wholeText', function () {
        if (!isText(this)) throw new TE('Illegal invocation');
        let first = this;
        for (let p = apply(prevGet, first, []); p !== null && isText(p); p = apply(prevGet, first, [])) first = p;
        let text = '';
        for (let n = first; n !== null && isText(n); n = apply(nextGet, n, [])) text += apply(dataGet, n, []);
        return text;
    });

    // ----- page visibility -----
    const isDocument = d => { try { return apply(typeGet, d, []) === 9; } catch (e) { return false; } };
    get('Document', 'visibilityState', function () { if (!isDocument(this)) throw new TE('Illegal invocation'); return this.defaultView === null ? 'hidden' : 'visible'; });
    get('Document', 'hidden', function () { if (!isDocument(this)) throw new TE('Illegal invocation'); return this.defaultView === null; });

    // ----- Navigation Timing Level 1 -----
    const perf = performance, now = () => Math.round(perf.timeOrigin + perf.now());
    const origin = Math.round(perf.timeOrigin);
    const times = {
        navigationStart: origin, unloadEventStart: 0, unloadEventEnd: 0, redirectStart: 0, redirectEnd: 0, fetchStart: origin,
        domainLookupStart: origin, domainLookupEnd: origin, connectStart: origin, connectEnd: origin, secureConnectionStart: 0,
        requestStart: origin, responseStart: origin, responseEnd: origin, domLoading: origin, domInteractive: 0,
        domContentLoadedEventStart: 0, domContentLoadedEventEnd: 0, domComplete: 0, loadEventStart: 0, loadEventEnd: 0,
    };
    const listen = EventTarget.prototype.addEventListener, later = setTimeout;
    apply(listen, document, ['readystatechange', function () {
        const state = document.readyState;
        if (state === 'interactive' && times.domInteractive === 0) times.domInteractive = now();
        if (state === 'complete' && times.domComplete === 0) times.domComplete = now();
    }, true]);
    apply(listen, document, ['DOMContentLoaded', function () {
        if (times.domInteractive === 0) times.domInteractive = now();
        times.domContentLoadedEventStart = now();
        later(function () { times.domContentLoadedEventEnd = now(); }, 0);
    }, true]);
    apply(listen, window, ['load', function () {
        if (times.domComplete === 0) times.domComplete = now();
        times.loadEventStart = now();
        later(function () { times.loadEventEnd = now(); }, 0);
    }, true]);
    const timing = Object.create(PerformanceTiming.prototype), navigation = Object.create(PerformanceNavigation.prototype);
    for (const name of Object.keys(times)) get('PerformanceTiming', name, function () { if (this !== timing) throw new TE('Illegal invocation'); return times[name]; });
    method('PerformanceTiming', 'toJSON', 0, function () { if (this !== timing) throw new TE('Illegal invocation'); return Object.assign({}, times); });
    get('PerformanceNavigation', 'type', function () { if (this !== navigation) throw new TE('Illegal invocation'); return 0; });
    get('PerformanceNavigation', 'redirectCount', function () { if (this !== navigation) throw new TE('Illegal invocation'); return 0; });
    method('PerformanceNavigation', 'toJSON', 0, function () { if (this !== navigation) throw new TE('Illegal invocation'); return { type: 0, redirectCount: 0 }; });
    for (const [name, value] of [['TYPE_NAVIGATE', 0], ['TYPE_RELOAD', 1], ['TYPE_BACK_FORWARD', 2], ['TYPE_RESERVED', 255]]) {
        Object.defineProperty(PerformanceNavigation, name, { value, enumerable: true });
        Object.defineProperty(PerformanceNavigation.prototype, name, { value, enumerable: true });
    }
    get('Performance', 'timing', function () { if (this !== perf) throw new TE('Illegal invocation'); return timing; });
    get('Performance', 'navigation', function () { if (this !== perf) throw new TE('Illegal invocation'); return navigation; });
    return out;
})"#;

/// The document node `this` is (the page's root for `document`).
fn this_document(this: &JsValue, context: &mut Context) -> JsResult<NodeId> {
    let node = this.as_object().and_then(|o| node_of(&o, context)).ok_or_else(illegal_invocation)?;
    let shared = dom(context)?;
    let dom = shared.borrow();
    let id = node.id.unwrap_or_else(|| dom.doc.root());
    if !dom.doc.contains(id) || !matches!(dom.doc.get(id).kind, NodeKind::Document) {
        return Err(illegal_invocation());
    }
    Ok(id)
}

/// XML's `Name` production.
fn xml_name(name: &str) -> bool {
    let start = |c: char| c == ':' || c == '_' || c.is_ascii_alphabetic() || c >= '\u{c0}';
    let mut chars = name.chars();
    chars.next().is_some_and(start) && chars.all(|c| start(c) || c == '-' || c == '.' || c.is_ascii_digit() || c == '\u{b7}')
}

/// `createProcessingInstruction(target, data)` (DOM §4.5).
fn create_processing_instruction(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let doc = this_document(this, context)?;
    if args.len() < 2 {
        return Err(JsNativeError::typ()
            .with_message(format!("Failed to execute 'createProcessingInstruction' on 'Document': 2 arguments required, but only {} present.", args.len()))
            .into());
    }
    let target = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    let data = args.get_or_undefined(1).to_string(context)?.to_std_string_escaped();
    if !xml_name(&target) {
        return Err(dom_exception("InvalidCharacterError", &format!("The target provided ('{target}') is not a valid name."), context));
    }
    if data.contains("?>") {
        return Err(dom_exception("InvalidCharacterError", "The data provided contains '?>'.", context));
    }
    let id = {
        let shared = dom(context)?;
        let mut dom = shared.borrow_mut();
        dom.generation += 1;
        let id = dom.doc.create_node(NodeKind::ProcessingInstruction { target, data });
        dom.doc.adopt_subtree(id, doc);
        id
    };
    wrap(id, context)
}

/// `createCDATASection(data)` (DOM §4.5): not in an HTML document.
fn create_cdata_section(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let doc = this_document(this, context)?;
    if args.is_empty() {
        return Err(JsNativeError::typ()
            .with_message("Failed to execute 'createCDATASection' on 'Document': 1 argument required, but only 0 present.")
            .into());
    }
    let data = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    let html = dom(context)?.borrow().doc.other_document(doc).is_none_or(|d| d.html);
    if html {
        return Err(dom_exception("NotSupportedError", "This operation is not supported for HTML documents.", context));
    }
    if data.contains("]]>") {
        return Err(dom_exception("InvalidCharacterError", "The data provided contains ']]>'.", context));
    }
    let id = {
        let shared = dom(context)?;
        let mut dom = shared.borrow_mut();
        dom.generation += 1;
        let id = dom.doc.create_cdata(&data);
        dom.doc.adopt_subtree(id, doc);
        id
    };
    wrap(id, context)
}

fn pi_target(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let node = this.as_object().and_then(|o| node_of(&o, context)).and_then(|n| n.id).ok_or_else(illegal_invocation)?;
    let shared = dom(context)?;
    let dom = shared.borrow();
    match dom.doc.contains(node).then(|| &dom.doc.get(node).kind) {
        Some(NodeKind::ProcessingInstruction { target, .. }) => Ok(crate::js_str(target)),
        _ => Err(illegal_invocation()),
    }
}

/// `markSplice(offset, count)`: the `data` assignment that follows is a
/// "replace data" of that part (for the live ranges).
pub(crate) fn mark_splice(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let offset = args.get_or_undefined(0).to_u32(context)?;
    let count = args.get_or_undefined(1).to_u32(context)?;
    dom(context)?.borrow_mut().doc.note_data_splice(offset, count);
    Ok(JsValue::undefined())
}

/// `Function.prototype.toString` over the engine's: the engine keeps the
/// source text of functions and arrows but answers a class with
/// `function Name() { [native code] }`, and pages test for `class` there
/// (Polymer's `/\bclass\b/.test(class{}.toString())`). A function made
/// from script that the engine has no text for is a class: it answers
/// `class Name { }`. The body is not the page's (the engine keeps none).
fn function_to_string(this: &JsValue, args: &[JsValue], original: &JsObject, context: &mut Context) -> JsResult<JsValue> {
    let text = original.call(this, args, context)?;
    let scripted = this.as_object().is_some_and(|o| o.downcast_ref::<boa_engine::builtins::function::OrdinaryFunction>().is_some());
    if !scripted {
        return Ok(text);
    }
    let Some(string) = text.as_string().map(|s| s.to_std_string_escaped()) else { return Ok(text) };
    match string.strip_prefix("function ").and_then(|rest| rest.strip_suffix("() { [native code] }")) {
        Some(name) if name.is_empty() => Ok(crate::js_str("class { }")),
        Some(name) => Ok(crate::js_str(&format!("class {name} {{ }}"))),
        None => Ok(text),
    }
}

/// The names of `document`'s element lists, by number.
///
/// `all` (HTML §3.1.7, obsolete but relied on: a script that compares a
/// value with `document.all` to tell `undefined` from it) is every
/// element of the document. Here it is a plain `HTMLCollection`: the
/// script engine has no `[[IsHTMLDDA]]` objects, so it is truthy and its
/// `typeof` is `"object"`, where browsers answer falsy and `"undefined"`.
pub(crate) const DOCUMENT_LISTS: [&str; 7] = ["images", "embeds", "plugins", "links", "scripts", "anchors", "all"];

/// Whether the HTML element `e` belongs to the document list `list`
/// (HTML §3.1.7).
pub(crate) fn in_document_list(list: u8, e: &browser_dom::Element) -> bool {
    if DOCUMENT_LISTS[list as usize] == "all" {
        return true;
    }
    if !e.is_html() {
        return false;
    }
    let local = &**e.local_name();
    match DOCUMENT_LISTS[list as usize] {
        "images" => local == "img",
        "embeds" | "plugins" => local == "embed",
        "links" => matches!(local, "a" | "area") && e.attr_ns("", "href").is_some(),
        "scripts" => local == "script",
        _ => local == "a" && e.attr_ns("", "name").is_some(),
    }
}

fn document_list(this: &JsValue, _: &[JsValue], list: &u8, context: &mut Context) -> JsResult<JsValue> {
    let doc = this_document(this, context)?;
    let shared = dom(context)?;
    if let Some(o) = shared.borrow().document_lists.get(&(doc, *list)) {
        return Ok(o.clone().into());
    }
    let value = collection_proxy(CollectionKind::DocumentList(DomNode { id: Some(doc) }, *list), context)?;
    if let Some(o) = value.as_object() {
        shared.borrow_mut().document_lists.insert((doc, *list), o.clone());
    }
    Ok(value)
}

fn method(object: &JsObject, name: &str, length: usize, function: NativeFunction, context: &mut Context) -> JsResult<()> {
    let function = FunctionObjectBuilder::new(context.realm(), function).name(JsString::from(name)).length(length).build();
    object.define_property_or_throw(
        JsString::from(name),
        PropertyDescriptor::builder().value(function).writable(true).enumerable(true).configurable(true),
        context,
    )?;
    Ok(())
}

fn accessor(object: &JsObject, name: &str, function: NativeFunction, context: &mut Context) -> JsResult<()> {
    let get = crate::getter(context, name, function);
    object.define_property_or_throw(JsString::from(name), PropertyDescriptor::builder().get(get).enumerable(true).configurable(true), context)?;
    Ok(())
}

/// Register the interfaces and members; after `Document`, `Performance`
/// and `DOMException`.
pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    let character_data = crate::members::interface_pair("CharacterData", context)?;
    let text = crate::members::interface_pair("Text", context)?;
    let pi = crate::window::interface("ProcessingInstruction", character_data, context)?;
    accessor(&pi, "target", NativeFunction::from_fn_ptr(pi_target), context)?;
    crate::window::interface("CDATASection", text, context)?;
    crate::window::interface("PerformanceTiming", None, context)?;
    crate::window::interface("PerformanceNavigation", None, context)?;
    if let Some((document, _)) = crate::members::interface_pair("Document", context)? {
        method(&document, "createProcessingInstruction", 2, NativeFunction::from_fn_ptr(create_processing_instruction), context)?;
        method(&document, "createCDATASection", 1, NativeFunction::from_fn_ptr(create_cdata_section), context)?;
        for (index, name) in DOCUMENT_LISTS.into_iter().enumerate() {
            accessor(&document, name, NativeFunction::from_copy_closure_with_captures(document_list, index as u8), context)?;
        }
    }
    if let Some((function, _)) = crate::members::interface_pair("Function", context)?
        && let Some(original) = function.get(js_string!("toString"), context)?.as_object()
    {
        let replaced = FunctionObjectBuilder::new(context.realm(), NativeFunction::from_copy_closure_with_captures(function_to_string, original))
            .name(js_string!("toString"))
            .length(0)
            .build();
        function.define_property_or_throw(
            js_string!("toString"),
            PropertyDescriptor::builder().value(replaced).writable(true).enumerable(false).configurable(true),
            context,
        )?;
    }
    let splice: JsValue = FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(mark_splice)).build().into();
    let given = [context.global_object().get(js_string!("DOMException"), context)?, splice];
    let factory = context.eval(Source::from_bytes(SOURCE.as_bytes()))?;
    let Some(entries) = factory.as_object().map(|f| f.call(&JsValue::undefined(), &given, context)).transpose()?.and_then(|v| v.as_object()) else {
        return Ok(());
    };
    crate::members::install(&entries, context)
}
