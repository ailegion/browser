//! DOM §5 Ranges (`AbstractRange`, `StaticRange`, `Range`,
//! `document.createRange`) and the Selection API's `Selection`
//! (`getSelection`).
//!
//! The algorithms are the standard's, in script over `Node`'s own
//! members (taken once). A live range's boundary points live with the
//! tree (`browser_dom::documents::RangeState`) so insertions and
//! removals move them.

use boa_engine::{
    Context, JsArgs, JsNativeError, JsResult, JsValue, NativeFunction, Source, js_string, object::FunctionObjectBuilder, object::builtins::JsArray,
};

use crate::dom::{dom, node_id_of, wrap};

const SOURCE: &str = r#"(function (rangeNew, rangeGet, rangeSet, rangeFree, resetScripts, markSplice, DOMException) {
    'use strict';
    const TE = TypeError, apply = Reflect.apply, WM = WeakMap;
    const wmGet = WM.prototype.get, wmSet = WM.prototype.set, wmHas = WM.prototype.has;
    const desc = (proto, name) => Object.getOwnPropertyDescriptor(proto, name);
    const N = Node.prototype, C = CharacterData.prototype;
    const g = name => { const f = desc(N, name).get; return n => apply(f, n, []); };
    const parentOf = g('parentNode'), firstOf = g('firstChild'), lastOf = g('lastChild'), nextOf = g('nextSibling'), prevOf = g('previousSibling');
    const typeOf = g('nodeType'), ownerOf = g('ownerDocument');
    const dataGet = desc(C, 'data').get, dataSet = desc(C, 'data').set;
    const dataOf = n => apply(dataGet, n, []), setData = (n, d) => apply(dataSet, n, [d]);
    const compare = N.compareDocumentPosition, cloneNode = N.cloneNode, appendChild = N.appendChild, insertBefore = N.insertBefore, removeChild = N.removeChild;
    const contains = N.contains;
    const D = Document.prototype, createFragment = D.createDocumentFragment, createElementNS = D.createElementNS;
    const E = Element.prototype, innerSet = desc(E, 'innerHTML').set, nsOf = desc(E, 'namespaceURI').get, localOf = desc(E, 'localName').get;
    const err = (what, name) => new DOMException(what, name);
    const isNode = v => { if (v === null || (typeof v !== 'object' && typeof v !== 'function')) return false; try { typeOf(v); return true; } catch (e) { return false; } };
    const isData = n => { const t = typeOf(n); return t === 3 || t === 4 || t === 7 || t === 8; };
    function lengthOf(n) {
        const t = typeOf(n);
        if (t === 10) return 0;
        if (isData(n)) return dataOf(n).length;
        let count = 0;
        for (let c = firstOf(n); c !== null; c = nextOf(c)) count++;
        return count;
    }
    function indexOf(n) { let i = 0; for (let p = prevOf(n); p !== null; p = prevOf(p)) i++; return i; }
    function rootOf(n) { for (let p = parentOf(n); p !== null; p = parentOf(n)) n = p; return n; }
    const isAncestor = (a, n) => a !== n && apply(contains, a, [n]);
    const inclusiveAncestor = (a, n) => apply(contains, a, [n]);
    // The position of boundary point A relative to B: -1 before, 0
    // equal, 1 after (DOM §5.2).
    function position(nA, oA, nB, oB) {
        if (nA === nB) return oA === oB ? 0 : oA < oB ? -1 : 1;
        if (apply(compare, nA, [nB]) & 2) return -position(nB, oB, nA, oA) || 0;
        if (isAncestor(nA, nB)) {
            let child = nB;
            while (parentOf(child) !== nA) child = parentOf(child);
            if (indexOf(child) < oA) return 1;
        }
        return -1;
    }
    const ranges = new WM(), statics = new WM();
    const registry = typeof FinalizationRegistry === 'function' ? new FinalizationRegistry(id => rangeFree(id)) : null;
    const illegal = () => new TE('Illegal invocation');
    const idOf = o => { if (o === null || typeof o !== 'object' || !apply(wmHas, ranges, [o])) throw illegal(); return apply(wmGet, ranges, [o]); };
    // [startNode, startOffset, endNode, endOffset]
    const bp = o => rangeGet(idOf(o));
    function create(proto, node) {
        const o = Object.create(proto);
        const id = rangeNew(node);
        apply(wmSet, ranges, [o, id]);
        if (registry !== null) registry.register(o, id);
        return o;
    }
    function setStart(o, node, offset) {
        if (typeOf(node) === 10) throw err('The node provided is a DocumentType.', 'InvalidNodeTypeError');
        if (offset > lengthOf(node)) throw err('The offset ' + offset + ' is larger than the node\'s length (' + lengthOf(node) + ').', 'IndexSizeError');
        const b = bp(o);
        if (rootOf(b[0]) !== rootOf(node) || position(node, offset, b[2], b[3]) === 1) rangeSet(idOf(o), node, offset, node, offset);
        else rangeSet(idOf(o), node, offset, b[2], b[3]);
    }
    function setEnd(o, node, offset) {
        if (typeOf(node) === 10) throw err('The node provided is a DocumentType.', 'InvalidNodeTypeError');
        if (offset > lengthOf(node)) throw err('The offset ' + offset + ' is larger than the node\'s length (' + lengthOf(node) + ').', 'IndexSizeError');
        const b = bp(o);
        if (rootOf(b[0]) !== rootOf(node) || position(node, offset, b[0], b[1]) === -1) rangeSet(idOf(o), node, offset, node, offset);
        else rangeSet(idOf(o), b[0], b[1], node, offset);
    }
    const out = [];
    const R = 'Range', A = 'AbstractRange', S = 'Selection';
    const get = (i, name, f) => out.push([i, name, f, undefined, undefined, 0, false]);
    const method = (i, name, length, f) => out.push([i, name, undefined, undefined, f, length, false]);
    const need = (n, given, what) => { if (given < n) throw new TE("Failed to execute " + what + ": " + n + " argument" + (n === 1 ? '' : 's') + " required, but only " + given + " present."); };
    const nodeArg = (v, what) => { if (!isNode(v)) throw new TE("Failed to execute " + what + ": parameter 1 is not of type 'Node'."); return v; };
    const points = o => {
        if (o !== null && typeof o === 'object' && apply(wmHas, statics, [o])) return apply(wmGet, statics, [o]);
        return bp(o);
    };
    get(A, 'startContainer', function () { return points(this)[0]; });
    get(A, 'startOffset', function () { return points(this)[1]; });
    get(A, 'endContainer', function () { return points(this)[2]; });
    get(A, 'endOffset', function () { return points(this)[3]; });
    get(A, 'collapsed', function () { const b = points(this); return b[0] === b[2] && b[1] === b[3]; });
    get(R, 'commonAncestorContainer', function () {
        const b = bp(this);
        let c = b[0];
        while (!inclusiveAncestor(c, b[2])) c = parentOf(c);
        return c;
    });
    method(R, 'setStart', 2, function (node, offset) { idOf(this); need(2, arguments.length, "'setStart' on 'Range'"); setStart(this, nodeArg(node, "'setStart' on 'Range'"), offset >>> 0); });
    method(R, 'setEnd', 2, function (node, offset) { idOf(this); need(2, arguments.length, "'setEnd' on 'Range'"); setEnd(this, nodeArg(node, "'setEnd' on 'Range'"), offset >>> 0); });
    function beside(name, start, after) {
        method(R, name, 1, function (node) {
            idOf(this);
            const what = "'" + name + "' on 'Range'";
            need(1, arguments.length, what);
            const parent = parentOf(nodeArg(node, what));
            if (parent === null) throw err('the given Node has no parent.', 'InvalidNodeTypeError');
            (start ? setStart : setEnd)(this, parent, indexOf(node) + (after ? 1 : 0));
        });
    }
    beside('setStartBefore', true, false); beside('setStartAfter', true, true); beside('setEndBefore', false, false); beside('setEndAfter', false, true);
    method(R, 'collapse', 0, function (toStart) {
        const b = bp(this);
        if (toStart) rangeSet(idOf(this), b[0], b[1], b[0], b[1]); else rangeSet(idOf(this), b[2], b[3], b[2], b[3]);
    });
    method(R, 'selectNode', 1, function (node) {
        const id = idOf(this);
        need(1, arguments.length, "'selectNode' on 'Range'");
        const parent = parentOf(nodeArg(node, "'selectNode' on 'Range'"));
        if (parent === null) throw err('the given Node has no parent.', 'InvalidNodeTypeError');
        const index = indexOf(node);
        rangeSet(id, parent, index, parent, index + 1);
    });
    method(R, 'selectNodeContents', 1, function (node) {
        const id = idOf(this);
        need(1, arguments.length, "'selectNodeContents' on 'Range'");
        if (typeOf(nodeArg(node, "'selectNodeContents' on 'Range'")) === 10) throw err('The node provided is a DocumentType.', 'InvalidNodeTypeError');
        rangeSet(id, node, 0, node, lengthOf(node));
    });
    method(R, 'compareBoundaryPoints', 2, function (how, source) {
        const a = bp(this);
        need(2, arguments.length, "'compareBoundaryPoints' on 'Range'");
        how = (+how) & 0xffff;
        if (source === null || typeof source !== 'object' || !apply(wmHas, ranges, [source])) throw new TE("Failed to execute 'compareBoundaryPoints' on 'Range': parameter 2 is not of type 'Range'.");
        if (how > 3) throw err("The comparison method provided must be one of 'START_TO_START', 'START_TO_END', 'END_TO_END' or 'END_TO_START'.", 'NotSupportedError');
        const b = bp(source);
        if (rootOf(a[0]) !== rootOf(b[0])) throw err('The two ranges are in different documents.', 'WrongDocumentError');
        if (how === 0) return position(a[0], a[1], b[0], b[1]);
        if (how === 1) return position(a[2], a[3], b[0], b[1]);
        if (how === 2) return position(a[2], a[3], b[2], b[3]);
        return position(a[0], a[1], b[2], b[3]);
    });
    // Whether `node` is contained in the range (§5.5): its start is after
    // the range's start and its end before the range's end.
    function contained(node, b) {
        return rootOf(node) === rootOf(b[0]) && position(node, 0, b[0], b[1]) === 1 && position(node, lengthOf(node), b[2], b[3]) === -1;
    }
    const partially = (node, b) => inclusiveAncestor(node, b[0]) !== inclusiveAncestor(node, b[2]);
    function replaceData(node, offset, count, data) { const old = dataOf(node); markSplice(offset, count); setData(node, old.slice(0, offset) + data + old.slice(offset + count)); }
    // The contained children of the common ancestor, in order.
    function containedChildren(common, b) {
        const list = [];
        for (let c = firstOf(common); c !== null; c = nextOf(c)) if (contained(c, b)) list.push(c);
        return list;
    }
    method(R, 'deleteContents', 0, function () {
        const id = idOf(this), b = bp(this);
        if (b[0] === b[2] && b[1] === b[3]) return;
        const sn = b[0], so = b[1], en = b[2], eo = b[3];
        if (sn === en && isData(sn)) { replaceData(sn, so, eo - so, ''); return; }
        // The contained nodes whose parent is not contained.
        const remove = [];
        (function walk(n) {
            for (let c = firstOf(n); c !== null; c = nextOf(c)) { if (contained(c, b)) remove.push(c); else walk(c); }
        })(rootOf(sn));
        let newNode, newOffset;
        if (inclusiveAncestor(sn, en)) { newNode = sn; newOffset = so; }
        else {
            let ref = sn;
            while (parentOf(ref) !== null && !inclusiveAncestor(parentOf(ref), en)) ref = parentOf(ref);
            newNode = parentOf(ref); newOffset = indexOf(ref) + 1;
        }
        if (isData(sn)) replaceData(sn, so, lengthOf(sn) - so, '');
        for (const n of remove) { const p = parentOf(n); if (p !== null) apply(removeChild, p, [n]); }
        if (isData(en)) replaceData(en, 0, eo, '');
        rangeSet(id, newNode, newOffset, newNode, newOffset);
    });
    function cloneOrExtract(o, extract) {
        const id = idOf(o), b = bp(o);
        const sn = b[0], so = b[1], en = b[2], eo = b[3];
        const doc = typeOf(sn) === 9 ? sn : ownerOf(sn);
        const fragment = apply(createFragment, doc, []);
        if (sn === en && so === eo) return fragment;
        if (sn === en && isData(sn)) {
            const clone = apply(cloneNode, sn, []);
            setData(clone, dataOf(sn).slice(so, eo));
            apply(appendChild, fragment, [clone]);
            if (extract) replaceData(sn, so, eo - so, '');
            return fragment;
        }
        let common = sn;
        while (!inclusiveAncestor(common, en)) common = parentOf(common);
        let firstPartial = null, lastPartial = null;
        if (!inclusiveAncestor(sn, en)) for (let c = firstOf(common); c !== null; c = nextOf(c)) if (partially(c, b)) { firstPartial = c; break; }
        if (!inclusiveAncestor(en, sn)) for (let c = lastOf(common); c !== null; c = prevOf(c)) if (partially(c, b)) { lastPartial = c; break; }
        const children = containedChildren(common, b);
        for (const c of children) if (typeOf(c) === 10) throw err('A DocumentType cannot be in a fragment.', 'HierarchyRequestError');
        let newNode, newOffset;
        if (inclusiveAncestor(sn, en)) { newNode = sn; newOffset = so; }
        else {
            let ref = sn;
            while (parentOf(ref) !== null && !inclusiveAncestor(parentOf(ref), en)) ref = parentOf(ref);
            newNode = parentOf(ref); newOffset = indexOf(ref) + 1;
        }
        const sub = create(Range.prototype, doc);
        if (firstPartial !== null && isData(firstPartial)) {
            const clone = apply(cloneNode, sn, []);
            setData(clone, dataOf(sn).slice(so));
            apply(appendChild, fragment, [clone]);
            if (extract) replaceData(sn, so, lengthOf(sn) - so, '');
        } else if (firstPartial !== null) {
            const clone = apply(cloneNode, firstPartial, []);
            apply(appendChild, fragment, [clone]);
            rangeSet(idOf(sub), sn, so, firstPartial, lengthOf(firstPartial));
            apply(appendChild, clone, [cloneOrExtract(sub, extract)]);
        }
        for (const c of children) apply(appendChild, fragment, [extract ? c : apply(cloneNode, c, [true])]);
        if (lastPartial !== null && isData(lastPartial)) {
            const clone = apply(cloneNode, en, []);
            setData(clone, dataOf(en).slice(0, eo));
            apply(appendChild, fragment, [clone]);
            if (extract) replaceData(en, 0, eo, '');
        } else if (lastPartial !== null) {
            const clone = apply(cloneNode, lastPartial, []);
            apply(appendChild, fragment, [clone]);
            rangeSet(idOf(sub), lastPartial, 0, en, eo);
            apply(appendChild, clone, [cloneOrExtract(sub, extract)]);
        }
        rangeFree(idOf(sub));
        if (extract) rangeSet(id, newNode, newOffset, newNode, newOffset);
        return fragment;
    }
    method(R, 'extractContents', 0, function () { return cloneOrExtract(this, true); });
    method(R, 'cloneContents', 0, function () { return cloneOrExtract(this, false); });
    function insert(o, node) {
        const id = idOf(o);
        let b = bp(o);
        const sn = b[0], so = b[1];
        const st = typeOf(sn);
        if (st === 7 || st === 8 || ((st === 3 || st === 4) && parentOf(sn) === null) || sn === node)
            throw err('The node cannot be inserted here.', 'HierarchyRequestError');
        let reference = (st === 3 || st === 4) ? sn : null;
        if (reference === null) { let i = 0; for (reference = firstOf(sn); reference !== null && i < so; reference = nextOf(reference)) i++; }
        const parent = reference === null ? sn : parentOf(reference);
        if (st === 3 || st === 4) reference = sn.splitText(so);
        if (node === reference) reference = nextOf(reference);
        const np = parentOf(node);
        if (np !== null) apply(removeChild, np, [node]);
        let newOffset = reference === null ? lengthOf(parent) : indexOf(reference);
        newOffset += typeOf(node) === 11 ? lengthOf(node) : 1;
        apply(insertBefore, parent, [node, reference]);
        b = bp(o);
        if (b[0] === b[2] && b[1] === b[3]) rangeSet(id, b[0], b[1], parent, newOffset);
    }
    method(R, 'insertNode', 1, function (node) { idOf(this); need(1, arguments.length, "'insertNode' on 'Range'"); insert(this, nodeArg(node, "'insertNode' on 'Range'")); });
    method(R, 'surroundContents', 1, function (parent) {
        const b = bp(this);
        need(1, arguments.length, "'surroundContents' on 'Range'");
        nodeArg(parent, "'surroundContents' on 'Range'");
        // A partially contained node that is not text.
        const root = rootOf(b[0]);
        let bad = false;
        (function walk(n) {
            for (let c = firstOf(n); c !== null && !bad; c = nextOf(c)) {
                const t = typeOf(c);
                if (t !== 3 && t !== 4 && partially(c, b)) bad = true;
                else walk(c);
            }
        })(root);
        if (bad) throw err('The Range has partially selected a non-Text node.', 'InvalidStateError');
        const t = typeOf(parent);
        if (t === 9 || t === 10 || t === 11) throw err('The node provided is of an invalid type.', 'InvalidNodeTypeError');
        const fragment = cloneOrExtract(this, true);
        while (firstOf(parent) !== null) apply(removeChild, parent, [firstOf(parent)]);
        insert(this, parent);
        apply(appendChild, parent, [fragment]);
        const index = indexOf(parent), p = parentOf(parent);
        rangeSet(idOf(this), p, index, p, index + 1);
    });
    method(R, 'cloneRange', 0, function () {
        const b = bp(this);
        const o = create(Range.prototype, b[0]);
        rangeSet(idOf(o), b[0], b[1], b[2], b[3]);
        return o;
    });
    method(R, 'detach', 0, function () { idOf(this); });
    function pointCheck(o, node, offset, what) {
        const b = bp(o);
        if (typeOf(node) === 10) throw err('The node provided is a DocumentType.', 'InvalidNodeTypeError');
        if (offset > lengthOf(node)) throw err('The offset ' + offset + ' is larger than the node\'s length (' + lengthOf(node) + ').', 'IndexSizeError');
        return b;
    }
    method(R, 'isPointInRange', 2, function (node, offset) {
        const b = bp(this);
        need(2, arguments.length, "'isPointInRange' on 'Range'");
        nodeArg(node, "'isPointInRange' on 'Range'");
        offset >>>= 0;
        if (rootOf(node) !== rootOf(b[0])) return false;
        pointCheck(this, node, offset);
        return position(node, offset, b[0], b[1]) !== -1 && position(node, offset, b[2], b[3]) !== 1;
    });
    method(R, 'comparePoint', 2, function (node, offset) {
        const b = bp(this);
        need(2, arguments.length, "'comparePoint' on 'Range'");
        nodeArg(node, "'comparePoint' on 'Range'");
        offset >>>= 0;
        if (rootOf(node) !== rootOf(b[0])) throw err('The node provided is in a different tree.', 'WrongDocumentError');
        pointCheck(this, node, offset);
        if (position(node, offset, b[0], b[1]) === -1) return -1;
        if (position(node, offset, b[2], b[3]) === 1) return 1;
        return 0;
    });
    method(R, 'intersectsNode', 1, function (node) {
        const b = bp(this);
        need(1, arguments.length, "'intersectsNode' on 'Range'");
        nodeArg(node, "'intersectsNode' on 'Range'");
        if (rootOf(node) !== rootOf(b[0])) return false;
        const parent = parentOf(node);
        if (parent === null) return true;
        const offset = indexOf(node);
        return position(parent, offset, b[2], b[3]) === -1 && position(parent, offset + 1, b[0], b[1]) === 1;
    });
    function stringify(o) {
        const b = bp(o);
        const sn = b[0], so = b[1], en = b[2], eo = b[3];
        const text = n => { const t = typeOf(n); return t === 3 || t === 4; };
        if (sn === en && text(sn)) return dataOf(sn).slice(so, eo);
        let s = '';
        if (text(sn)) s += dataOf(sn).slice(so);
        (function walk(n) {
            for (let c = firstOf(n); c !== null; c = nextOf(c)) { if (text(c)) { if (contained(c, b)) s += dataOf(c); } else walk(c); }
        })(rootOf(sn));
        if (text(en)) s += dataOf(en).slice(0, eo);
        return s;
    }
    method(R, 'toString', 0, function () { return stringify(this); });
    method(R, 'createContextualFragment', 1, function (markup) {
        const b = bp(this);
        need(1, arguments.length, "'createContextualFragment' on 'Range'");
        markup = String(markup);
        let node = b[0], element = null;
        const t = typeOf(node);
        if (t === 1) element = node; else if (t === 3 || t === 4 || t === 8) { const p = parentOf(node); if (p !== null && typeOf(p) === 1) element = p; }
        const doc = t === 9 ? node : ownerOf(node);
        const HTML = 'http://www.w3.org/1999/xhtml';
        let ns = HTML, local = 'body';
        if (element !== null && !(apply(nsOf, element, []) === HTML && apply(localOf, element, []) === 'html')) { ns = apply(nsOf, element, []); local = apply(localOf, element, []); }
        const context = apply(createElementNS, doc, [ns, local]);
        apply(innerSet, context, [markup]);
        const source = local === 'template' && ns === HTML ? context.content : context;
        resetScripts(source);
        const fragment = apply(createFragment, doc, []);
        while (firstOf(source) !== null) apply(appendChild, fragment, [firstOf(source)]);
        return fragment;
    });
    // CSSOM View's extensions: no text geometry is exposed yet.
    method(R, 'getClientRects', 0, function () { idOf(this); return []; });
    method(R, 'getBoundingClientRect', 0, function () { idOf(this); return new DOMRect(0, 0, 0, 0); });

    // ----- Selection (Selection API) -----
    const selection = Object.create(Selection.prototype);
    // The selection's range (or null) and its direction.
    let current = null, backwards = false;
    const sel = o => { if (o !== selection) throw illegal(); };
    const anchor = () => { if (current === null) return [null, 0]; const b = bp(current); return backwards ? [b[2], b[3]] : [b[0], b[1]]; };
    const focus = () => { if (current === null) return [null, 0]; const b = bp(current); return backwards ? [b[0], b[1]] : [b[2], b[3]]; };
    const inDocument = n => rootOf(n) === document;
    get(S, 'anchorNode', function () { sel(this); return anchor()[0]; });
    get(S, 'anchorOffset', function () { sel(this); return anchor()[1]; });
    get(S, 'focusNode', function () { sel(this); return focus()[0]; });
    get(S, 'focusOffset', function () { sel(this); return focus()[1]; });
    get(S, 'isCollapsed', function () { sel(this); if (current === null) return true; const b = bp(current); return b[0] === b[2] && b[1] === b[3]; });
    get(S, 'rangeCount', function () { sel(this); return current === null ? 0 : 1; });
    get(S, 'type', function () { sel(this); if (current === null) return 'None'; const b = bp(current); return b[0] === b[2] && b[1] === b[3] ? 'Caret' : 'Range'; });
    get(S, 'direction', function () { sel(this); if (current === null) return 'none'; const b = bp(current); return b[0] === b[2] && b[1] === b[3] ? 'none' : backwards ? 'backward' : 'forward'; });
    method(S, 'getRangeAt', 1, function (index) {
        sel(this);
        need(1, arguments.length, "'getRangeAt' on 'Selection'");
        if ((index >>> 0) !== 0 || current === null) throw err((index >>> 0) + ' is not a valid index.', 'IndexSizeError');
        return current;
    });
    method(S, 'addRange', 1, function (range) {
        sel(this);
        need(1, arguments.length, "'addRange' on 'Selection'");
        const b = bp(range);
        if (!inDocument(b[0]) || current !== null) return;
        current = range; backwards = false;
    });
    method(S, 'removeRange', 1, function (range) {
        sel(this);
        need(1, arguments.length, "'removeRange' on 'Selection'");
        idOf(range);
        if (range !== current) throw err('The given range is not in the selection.', 'NotFoundError');
        current = null;
    });
    const clear = function () { sel(this); current = null; };
    method(S, 'removeAllRanges', 0, clear); method(S, 'empty', 0, clear);
    const collapse = function (node, offset) {
        sel(this);
        need(1, arguments.length, "'collapse' on 'Selection'");
        if (node === null || node === undefined) { current = null; return; }
        nodeArg(node, "'collapse' on 'Selection'");
        offset >>>= 0;
        if (typeOf(node) === 10) throw err('The node provided is a DocumentType.', 'InvalidNodeTypeError');
        if (offset > lengthOf(node)) throw err('The offset ' + offset + ' is larger than the node\'s length.', 'IndexSizeError');
        if (!inDocument(node)) return;
        const r = create(Range.prototype, node);
        rangeSet(idOf(r), node, offset, node, offset);
        current = r; backwards = false;
    };
    method(S, 'collapse', 1, collapse); method(S, 'setPosition', 1, collapse);
    method(S, 'collapseToStart', 0, function () {
        sel(this);
        if (current === null) throw err('there is no selection.', 'InvalidStateError');
        const b = bp(current), r = create(Range.prototype, b[0]);
        rangeSet(idOf(r), b[0], b[1], b[0], b[1]);
        current = r; backwards = false;
    });
    method(S, 'collapseToEnd', 0, function () {
        sel(this);
        if (current === null) throw err('there is no selection.', 'InvalidStateError');
        const b = bp(current), r = create(Range.prototype, b[2]);
        rangeSet(idOf(r), b[2], b[3], b[2], b[3]);
        current = r; backwards = false;
    });
    function setBoth(aN, aO, fN, fO) {
        const r = create(Range.prototype, aN);
        if (position(aN, aO, fN, fO) === 1) { rangeSet(idOf(r), fN, fO, aN, aO); backwards = true; }
        else { rangeSet(idOf(r), aN, aO, fN, fO); backwards = false; }
        current = r;
    }
    method(S, 'extend', 1, function (node, offset) {
        sel(this);
        need(1, arguments.length, "'extend' on 'Selection'");
        nodeArg(node, "'extend' on 'Selection'");
        offset >>>= 0;
        if (!inDocument(node)) return;
        if (current === null) throw err('This Selection object does not have any Ranges.', 'InvalidStateError');
        if (offset > lengthOf(node)) throw err('The offset ' + offset + ' is larger than the node\'s length.', 'IndexSizeError');
        const a = anchor();
        if (rootOf(a[0]) !== rootOf(node)) { const r = create(Range.prototype, node); rangeSet(idOf(r), node, offset, node, offset); current = r; backwards = false; }
        else setBoth(a[0], a[1], node, offset);
    });
    method(S, 'setBaseAndExtent', 4, function (aN, aO, fN, fO) {
        sel(this);
        need(4, arguments.length, "'setBaseAndExtent' on 'Selection'");
        nodeArg(aN, "'setBaseAndExtent' on 'Selection'");
        if (!isNode(fN)) throw new TE("Failed to execute 'setBaseAndExtent' on 'Selection': parameter 3 is not of type 'Node'.");
        aO >>>= 0; fO >>>= 0;
        if (aO > lengthOf(aN) || fO > lengthOf(fN)) throw err('The offset is larger than the node\'s length.', 'IndexSizeError');
        if (!inDocument(aN) || !inDocument(fN)) return;
        setBoth(aN, aO, fN, fO);
    });
    method(S, 'selectAllChildren', 1, function (node) {
        sel(this);
        need(1, arguments.length, "'selectAllChildren' on 'Selection'");
        nodeArg(node, "'selectAllChildren' on 'Selection'");
        if (typeOf(node) === 10) throw err('The node provided is a DocumentType.', 'InvalidNodeTypeError');
        if (!inDocument(node)) return;
        const r = create(Range.prototype, node);
        rangeSet(idOf(r), node, 0, node, lengthOf(node));
        current = r; backwards = false;
    });
    method(S, 'deleteFromDocument', 0, function () { sel(this); if (current !== null) current.deleteContents(); });
    method(S, 'containsNode', 1, function (node, partial) {
        sel(this);
        need(1, arguments.length, "'containsNode' on 'Selection'");
        nodeArg(node, "'containsNode' on 'Selection'");
        if (current === null || !inDocument(node)) return false;
        const b = bp(current);
        const startsAfter = position(node, 0, b[0], b[1]) !== -1, endsBefore = position(node, lengthOf(node), b[2], b[3]) !== 1;
        if (partial) return position(node, lengthOf(node), b[0], b[1]) === 1 && position(node, 0, b[2], b[3]) === -1;
        return startsAfter && endsBefore;
    });
    method(S, 'getComposedRanges', 0, function () {
        sel(this);
        if (current === null) return [];
        const b = bp(current);
        return [new StaticRange({ startContainer: b[0], startOffset: b[1], endContainer: b[2], endOffset: b[3] })];
    });
    method(S, 'modify', 0, function () { sel(this); });
    method(S, 'toString', 0, function () { sel(this); return current === null ? '' : stringify(current); });
    const getSelection = function () { return selection; };
    method('Document', 'getSelection', 0, function () { return this === document ? selection : null; });
    method('Document', 'createRange', 0, function () { if (!isNode(this) || typeOf(this) !== 9) throw illegal(); return create(Range.prototype, this); });
    for (const [name, value] of [['START_TO_START', 0], ['START_TO_END', 1], ['END_TO_END', 2], ['END_TO_START', 3]]) {
        Object.defineProperty(Range, name, { value, enumerable: true });
        Object.defineProperty(Range.prototype, name, { value, enumerable: true });
    }
    return {
        entries: out,
        getSelection,
        newRange: function (target) { return create(target && target.prototype || Range.prototype, document); },
        newStatic: function (target, init) {
            if (init === null || typeof init !== 'object') throw new TE("Failed to construct 'StaticRange': 1 argument required, but only 0 present.");
            const sn = init.startContainer, so = init.startOffset >>> 0, en = init.endContainer, eo = init.endOffset >>> 0;
            if (!isNode(sn) || !isNode(en)) throw new TE("Failed to construct 'StaticRange': Failed to read the 'startContainer' property from 'StaticRangeInit': Failed to convert value to 'Node'.");
            for (const n of [sn, en]) { const t = typeOf(n); if (t === 10 || t === 2) throw err('Neither start nor end container can be a DocumentType or Attr node.', 'InvalidNodeTypeError'); }
            const o = Object.create(target && target.prototype || StaticRange.prototype);
            apply(wmSet, statics, [o, [sn, so, en, eo]]);
            return o;
        },
    };
})"#;

fn range_new(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let node = node_id_of(args.get_or_undefined(0), context)?.ok_or_else(|| JsNativeError::typ().with_message("not a node"))?;
    let index = dom(context)?.borrow_mut().doc.new_range(node);
    Ok((index as u32).into())
}

/// `[startNode, startOffset, endNode, endOffset]` of a range; a boundary
/// node that is gone reads as the document.
fn range_get(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let index = args.get_or_undefined(0).to_u32(context)? as usize;
    let (start, end) = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        let root = dom.doc.root();
        let point = |p: (browser_dom::NodeId, u32)| if dom.doc.contains(p.0) { p } else { (root, 0) };
        match dom.doc.range(index) {
            Some(r) => (point(r.start), point(r.end)),
            None => ((root, 0), (root, 0)),
        }
    };
    let values = [wrap(start.0, context)?, start.1.into(), wrap(end.0, context)?, end.1.into()];
    Ok(JsArray::from_iter(values, context).into())
}

fn range_set(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let index = args.get_or_undefined(0).to_u32(context)? as usize;
    let start = node_id_of(args.get_or_undefined(1), context)?;
    let start_offset = args.get_or_undefined(2).to_u32(context)?;
    let end = node_id_of(args.get_or_undefined(3), context)?;
    let end_offset = args.get_or_undefined(4).to_u32(context)?;
    if let (Some(start), Some(end)) = (start, end) {
        dom(context)?.borrow_mut().doc.set_range(index, (start, start_offset), (end, end_offset));
    }
    Ok(JsValue::undefined())
}

fn range_free(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let index = args.get_or_undefined(0).to_u32(context)? as usize;
    dom(context)?.borrow_mut().doc.free_range(index);
    Ok(JsValue::undefined())
}

/// The `<script>` elements under a node are as a script made them (DOM
/// Parsing, `createContextualFragment`): they run when inserted.
fn reset_scripts(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let Some(root) = node_id_of(args.get_or_undefined(0), context)? {
        let shared = dom(context)?;
        let mut dom = shared.borrow_mut();
        let scripts: Vec<browser_dom::NodeId> = dom.doc.descendants(root).filter(|&d| dom.doc.is_script_element(d)).collect();
        for script in scripts {
            dom.doc.reset_script(script);
        }
    }
    Ok(JsValue::undefined())
}

/// What `new Range()` and `new StaticRange(init)` call: the scripted
/// makers, kept by the realm.
#[derive(Clone, boa_gc::Trace, boa_gc::Finalize)]
struct Maker(boa_engine::JsObject);

fn construct(new_target: &JsValue, args: &[JsValue], maker: &Maker, context: &mut Context) -> JsResult<JsValue> {
    if new_target.is_undefined() {
        return Err(JsNativeError::typ().with_message("Please use the 'new' operator, this DOM object constructor cannot be called as a function.").into());
    }
    maker.0.call(&JsValue::undefined(), &[new_target.clone(), args.get_or_undefined(0).clone()], context)
}

/// Register the interfaces and members; after `Document`, `DOMRect` and
/// `DOMException`.
pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    let global = context.global_object();
    let mut given: Vec<JsValue> = Vec::new();
    for f in [range_new, range_get, range_set, range_free, reset_scripts, crate::platform::mark_splice] {
        given.push(FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(f)).build().into());
    }
    given.push(global.get(js_string!("DOMException"), context)?);
    // The interfaces first (the script reads their prototypes); the
    // constructors of `Range` and `StaticRange` call into the script, so
    // they are made with a holder the script's makers are put in after.
    let holder = boa_engine::JsObject::with_null_proto();
    let range_maker = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure_with_captures(
            |_, args, holder: &boa_engine::JsObject, context| {
                let f = holder.get(js_string!("newRange"), context)?;
                f.as_callable().map_or(Ok(JsValue::undefined()), |f| f.call(&JsValue::undefined(), args, context))
            },
            holder.clone(),
        ),
    )
    .build();
    let static_maker = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure_with_captures(
            |_, args, holder: &boa_engine::JsObject, context| {
                let f = holder.get(js_string!("newStatic"), context)?;
                f.as_callable().map_or(Ok(JsValue::undefined()), |f| f.call(&JsValue::undefined(), args, context))
            },
            holder.clone(),
        ),
    )
    .build();
    let abstract_proto = crate::window::interface("AbstractRange", None, context)?;
    let abstract_pair = crate::members::interface_pair("AbstractRange", context)?;
    let _ = abstract_proto;
    crate::window::interface_with(
        "Range",
        abstract_pair.clone(),
        NativeFunction::from_copy_closure_with_captures(construct, Maker(range_maker.into())),
        context,
    )?;
    crate::window::interface_with(
        "StaticRange",
        abstract_pair,
        NativeFunction::from_copy_closure_with_captures(construct, Maker(static_maker.into())),
        context,
    )?;
    crate::window::interface("Selection", None, context)?;
    let factory = context.eval(Source::from_bytes(SOURCE.as_bytes()))?;
    let Some(made) = factory.as_object().map(|f| f.call(&JsValue::undefined(), &given, context)).transpose()?.and_then(|v| v.as_object()) else {
        return Ok(());
    };
    for name in ["newRange", "newStatic"] {
        let value = made.get(boa_engine::JsString::from(name), context)?;
        holder.set(boa_engine::JsString::from(name), value, false, context)?;
    }
    let get_selection = made.get(js_string!("getSelection"), context)?;
    global.define_property_or_throw(
        js_string!("getSelection"),
        boa_engine::property::PropertyDescriptor::builder().value(get_selection).writable(true).enumerable(true).configurable(true),
        context,
    )?;
    let Some(entries) = made.get(js_string!("entries"), context)?.as_object() else { return Ok(()) };
    crate::members::install(&entries, context)
}
