//! DOM §6 Traversal: `NodeFilter`, `TreeWalker`, `NodeIterator`,
//! `document.createTreeWalker` and `document.createNodeIterator`.
//!
//! The algorithms are the standard's, written in script over `Node`'s
//! own getters (taken once, so a page that replaces them changes
//! nothing). A `NodeIterator`'s position lives with the tree
//! (`browser_dom::documents::NodeIteratorState`) so a removal moves it.

use boa_engine::{
    Context, JsArgs, JsNativeError, JsResult, JsString, JsValue, NativeFunction, Source, js_string, object::FunctionObjectBuilder,
    property::PropertyDescriptor,
};

use crate::dom::{dom, node_id_of, wrap};

const SOURCE: &str = r#"(function (iterNew, iterRef, iterBefore, iterSet, DOMException) {
    'use strict';
    const TE = TypeError, apply = Reflect.apply, WM = WeakMap;
    const wmGet = WM.prototype.get, wmSet = WM.prototype.set, wmHas = WM.prototype.has;
    const getter = name => Object.getOwnPropertyDescriptor(Node.prototype, name).get;
    const gParent = getter('parentNode'), gFirst = getter('firstChild'), gLast = getter('lastChild');
    const gNext = getter('nextSibling'), gPrev = getter('previousSibling'), gType = getter('nodeType');
    const parentOf = n => apply(gParent, n, []), firstOf = n => apply(gFirst, n, []), lastOf = n => apply(gLast, n, []);
    const nextOf = n => apply(gNext, n, []), prevOf = n => apply(gPrev, n, []);
    const ACCEPT = 1, REJECT = 2, SKIP = 3;
    const walkers = new WM(), iterators = new WM();
    const illegal = () => new TE('Illegal invocation');
    const walker = o => { if (o === null || typeof o !== 'object' || !apply(wmHas, walkers, [o])) throw illegal(); return apply(wmGet, walkers, [o]); };
    const iterator = o => { if (o === null || typeof o !== 'object' || !apply(wmHas, iterators, [o])) throw illegal(); return apply(wmGet, iterators, [o]); };
    function isNode(v) {
        if (v === null || (typeof v !== 'object' && typeof v !== 'function')) return false;
        try { apply(gType, v, []); return true; } catch (e) { return false; }
    }
    // DOM "filter" (§6): the active flag, whatToShow, then the callback
    // (a function, or an object's `acceptNode`).
    function filter(s, node) {
        if (s.active) throw new DOMException('The filter is already running.', 'InvalidStateError');
        const n = apply(gType, node, []) - 1;
        if (!((1 << n) & s.whatToShow)) return SKIP;
        const f = s.filter;
        if (f === null) return ACCEPT;
        s.active = true;
        let result;
        try {
            if (typeof f === 'function') result = apply(f, undefined, [node]);
            else {
                const accept = f.acceptNode;
                if (typeof accept !== 'function') throw new TE("NodeFilter object does not have an acceptNode member that is a function.");
                result = apply(accept, f, [node]);
            }
        } finally { s.active = false; }
        return (+result) & 0xffff;
    }
    function make(proto, map, root, whatToShow, f, what) {
        if (!isNode(root)) throw new TE("Failed to execute '" + what + "' on 'Document': parameter 1 is not of type 'Node'.");
        whatToShow = whatToShow === undefined ? 0xFFFFFFFF : whatToShow >>> 0;
        if (f === undefined) f = null;
        if (f !== null && typeof f !== 'object' && typeof f !== 'function')
            throw new TE("Failed to execute '" + what + "' on 'Document': parameter 3 is not of type 'NodeFilter'.");
        const o = Object.create(proto);
        apply(wmSet, map, [o, { root, whatToShow, filter: f, active: false, current: root, id: -1 }]);
        return o;
    }
    function children(s, first) {
        let node = first ? firstOf(s.current) : lastOf(s.current);
        while (node !== null) {
            const result = filter(s, node);
            if (result === ACCEPT) { s.current = node; return node; }
            if (result === SKIP) {
                const child = first ? firstOf(node) : lastOf(node);
                if (child !== null) { node = child; continue; }
            }
            while (node !== null) {
                const sibling = first ? nextOf(node) : prevOf(node);
                if (sibling !== null) { node = sibling; break; }
                const parent = parentOf(node);
                if (parent === null || parent === s.root || parent === s.current) return null;
                node = parent;
            }
        }
        return null;
    }
    function siblings(s, next) {
        let node = s.current;
        if (node === s.root) return null;
        for (;;) {
            let sibling = next ? nextOf(node) : prevOf(node);
            while (sibling !== null) {
                node = sibling;
                const result = filter(s, node);
                if (result === ACCEPT) { s.current = node; return node; }
                sibling = next ? firstOf(node) : lastOf(node);
                if (result === REJECT || sibling === null) sibling = next ? nextOf(node) : prevOf(node);
            }
            node = parentOf(node);
            if (node === null || node === s.root) return null;
            if (filter(s, node) === ACCEPT) return null;
        }
    }
    const out = [];
    const W = 'TreeWalker', I = 'NodeIterator', D = 'Document';
    const get = (i, name, f) => out.push([i, name, f, undefined, undefined, 0, false]);
    const method = (i, name, length, f) => out.push([i, name, undefined, undefined, f, length, false]);
    get(W, 'root', function () { return walker(this).root; });
    get(W, 'whatToShow', function () { return walker(this).whatToShow; });
    get(W, 'filter', function () { return walker(this).filter; });
    out.push([W, 'currentNode', function () { return walker(this).current; }, function (node) {
        const s = walker(this);
        if (!isNode(node)) throw new TE("Failed to set the 'currentNode' property on 'TreeWalker': Failed to convert value to 'Node'.");
        s.current = node;
    }, undefined, 0, false]);
    method(W, 'parentNode', 0, function () {
        const s = walker(this);
        let node = s.current;
        while (node !== null && node !== s.root) {
            node = parentOf(node);
            if (node !== null && filter(s, node) === ACCEPT) { s.current = node; return node; }
        }
        return null;
    });
    method(W, 'firstChild', 0, function () { return children(walker(this), true); });
    method(W, 'lastChild', 0, function () { return children(walker(this), false); });
    method(W, 'nextSibling', 0, function () { return siblings(walker(this), true); });
    method(W, 'previousSibling', 0, function () { return siblings(walker(this), false); });
    method(W, 'previousNode', 0, function () {
        const s = walker(this);
        let node = s.current;
        while (node !== s.root) {
            let sibling = prevOf(node);
            while (sibling !== null) {
                node = sibling;
                let result = filter(s, node);
                while (result !== REJECT && lastOf(node) !== null) { node = lastOf(node); result = filter(s, node); }
                if (result === ACCEPT) { s.current = node; return node; }
                sibling = prevOf(node);
            }
            if (node === s.root || parentOf(node) === null) return null;
            node = parentOf(node);
            if (filter(s, node) === ACCEPT) { s.current = node; return node; }
        }
        return null;
    });
    method(W, 'nextNode', 0, function () {
        const s = walker(this);
        let node = s.current, result = ACCEPT;
        for (;;) {
            while (result !== REJECT && firstOf(node) !== null) {
                node = firstOf(node);
                result = filter(s, node);
                if (result === ACCEPT) { s.current = node; return node; }
            }
            let sibling = null, temporary = node;
            while (temporary !== null) {
                if (temporary === s.root) return null;
                sibling = nextOf(temporary);
                if (sibling !== null) { node = sibling; break; }
                temporary = parentOf(temporary);
            }
            if (sibling === null) return null;
            result = filter(s, node);
            if (result === ACCEPT) { s.current = node; return node; }
        }
    });
    get(I, 'root', function () { return iterator(this).root; });
    get(I, 'whatToShow', function () { return iterator(this).whatToShow; });
    get(I, 'filter', function () { return iterator(this).filter; });
    get(I, 'referenceNode', function () { return iterRef(iterator(this).id); });
    get(I, 'pointerBeforeReferenceNode', function () { return iterBefore(iterator(this).id); });
    function following(node, root) {
        const child = firstOf(node);
        if (child !== null) return child;
        while (node !== null && node !== root) {
            const sibling = nextOf(node);
            if (sibling !== null) return sibling;
            node = parentOf(node);
        }
        return null;
    }
    function preceding(node, root) {
        if (node === root) return null;
        let sibling = prevOf(node);
        if (sibling === null) return parentOf(node);
        while (lastOf(sibling) !== null) sibling = lastOf(sibling);
        return sibling;
    }
    function traverse(s, next) {
        let node = iterRef(s.id), before = iterBefore(s.id);
        for (;;) {
            if (next) {
                if (!before) { node = following(node, s.root); if (node === null) return null; }
                else before = false;
            } else {
                if (before) { node = preceding(node, s.root); if (node === null) return null; }
                else before = true;
            }
            if (filter(s, node) === ACCEPT) break;
        }
        iterSet(s.id, node, before);
        return node;
    }
    method(I, 'nextNode', 0, function () { return traverse(iterator(this), true); });
    method(I, 'previousNode', 0, function () { return traverse(iterator(this), false); });
    method(I, 'detach', 0, function () { iterator(this); });
    method(D, 'createTreeWalker', 1, function (root, whatToShow, f) {
        if (!isNode(this) || apply(gType, this, []) !== 9) throw illegal();
        if (arguments.length === 0) throw new TE("Failed to execute 'createTreeWalker' on 'Document': 1 argument required, but only 0 present.");
        return make(TreeWalker.prototype, walkers, root, whatToShow, f, 'createTreeWalker');
    });
    method(D, 'createNodeIterator', 1, function (root, whatToShow, f) {
        if (!isNode(this) || apply(gType, this, []) !== 9) throw illegal();
        if (arguments.length === 0) throw new TE("Failed to execute 'createNodeIterator' on 'Document': 1 argument required, but only 0 present.");
        const o = make(NodeIterator.prototype, iterators, root, whatToShow, f, 'createNodeIterator');
        apply(wmGet, iterators, [o]).id = iterNew(root);
        return o;
    });
    return out;
})"#;

fn iter_new(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let root = node_id_of(args.get_or_undefined(0), context)?.ok_or_else(|| JsNativeError::typ().with_message("not a node"))?;
    let index = dom(context)?.borrow_mut().doc.new_node_iterator(root);
    Ok((index as u32).into())
}

fn iter_state(args: &[JsValue], context: &mut Context) -> JsResult<Option<(browser_dom::NodeId, bool)>> {
    let index = args.get_or_undefined(0).to_u32(context)? as usize;
    let shared = dom(context)?;
    let dom = shared.borrow();
    Ok(dom.doc.node_iterator(index).filter(|s| dom.doc.contains(s.reference)).map(|s| (s.reference, s.before)))
}

fn iter_ref(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    match iter_state(args, context)? {
        Some((reference, _)) => wrap(reference, context),
        None => Ok(JsValue::null()),
    }
}

fn iter_before(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(iter_state(args, context)?.is_none_or(|(_, before)| before).into())
}

fn iter_set(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let index = args.get_or_undefined(0).to_u32(context)? as usize;
    let before = args.get_or_undefined(2).to_boolean();
    if let Some(node) = node_id_of(args.get_or_undefined(1), context)? {
        dom(context)?.borrow_mut().doc.set_node_iterator(index, node, before);
    }
    Ok(JsValue::undefined())
}

/// Register the interfaces and members; after `Document` and
/// `DOMException`.
pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    // `NodeFilter`: a callback interface object holding the constants.
    let filter: boa_engine::JsObject = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(|_, _, _| Err(JsNativeError::typ().with_message("Illegal constructor").into())),
    )
    .name(js_string!("NodeFilter"))
    .length(0)
    .constructor(true)
    .build()
    .into();
    let constants: [(&str, u32); 16] = [
        ("FILTER_ACCEPT", 1),
        ("FILTER_REJECT", 2),
        ("FILTER_SKIP", 3),
        ("SHOW_ALL", 0xFFFF_FFFF),
        ("SHOW_ELEMENT", 0x1),
        ("SHOW_ATTRIBUTE", 0x2),
        ("SHOW_TEXT", 0x4),
        ("SHOW_CDATA_SECTION", 0x8),
        ("SHOW_ENTITY_REFERENCE", 0x10),
        ("SHOW_ENTITY", 0x20),
        ("SHOW_PROCESSING_INSTRUCTION", 0x40),
        ("SHOW_COMMENT", 0x80),
        ("SHOW_DOCUMENT", 0x100),
        ("SHOW_DOCUMENT_TYPE", 0x200),
        ("SHOW_DOCUMENT_FRAGMENT", 0x400),
        ("SHOW_NOTATION", 0x800),
    ];
    for (name, value) in constants {
        filter.define_property_or_throw(
            JsString::from(name),
            PropertyDescriptor::builder().value(f64::from(value)).writable(false).enumerable(true).configurable(false),
            context,
        )?;
    }
    context.global_object().define_property_or_throw(
        js_string!("NodeFilter"),
        PropertyDescriptor::builder().value(filter).writable(true).enumerable(false).configurable(true),
        context,
    )?;
    crate::window::interface("TreeWalker", None, context)?;
    crate::window::interface("NodeIterator", None, context)?;
    let global = context.global_object();
    let mut given: Vec<JsValue> = Vec::new();
    for f in [iter_new, iter_ref, iter_before, iter_set] {
        given.push(FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(f)).build().into());
    }
    given.push(global.get(js_string!("DOMException"), context)?);
    let factory = context.eval(Source::from_bytes(SOURCE.as_bytes()))?;
    let Some(entries) = factory.as_object().map(|f| f.call(&JsValue::undefined(), &given, context)).transpose()?.and_then(|v| v.as_object()) else {
        return Ok(());
    };
    crate::members::install(&entries, context)
}
