//! Web Animations (W3C `web-animations-1`): `AnimationTimeline`,
//! `DocumentTimeline`, `Animation`, `AnimationEffect`, `KeyframeEffect`,
//! `AnimationPlaybackEvent`, `document.timeline`, `Element.animate()`
//! and `getAnimations()`.
//!
//! This is the timing model and the programming interface: timelines,
//! the play, pause, finish, cancel, reverse and seek procedures, the
//! pending tasks that become ready at the next frame, the ready and
//! finished promises, the `finish`, `cancel` and `remove` events, effect
//! timing (phases, iterations, directions, easing functions), keyframe
//! processing, and the removal of replaced animations.
//!
//! A frame is `ScriptHost::run_animation_frames`: `update` (timelines
//! take the frame's time, pending tasks run, finished states are
//! updated, replaced animations removed), a microtask checkpoint, `send`
//! (the queued events, in order), the frame callbacks, `end`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
use boa_engine::{Context, JsArgs, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, Source, js_string};

/// What the host keeps of the animations of a document.
#[derive(Default)]
pub(crate) struct Animations {
    /// Whether an animation needs the next frame (one is running, has a
    /// pending task, or has an event queued).
    pub(crate) needs_frame: Cell<bool>,
    pub(crate) update: RefCell<Option<JsObject>>,
    pub(crate) send: RefCell<Option<JsObject>>,
    pub(crate) end: RefCell<Option<JsObject>>,
}

pub(crate) type SharedAnimations = Rc<Animations>;

const SOURCE: &str = r#"(function (DOMException, makeEvent, constructEvent, eventValue, dispatchTrusted, setNeedsFrame) {
    'use strict';
    const TE = TypeError, apply = Reflect.apply, WM = WeakMap, P = Promise, ITER = Symbol.iterator, M = Math, ET = EventTarget;
    const wmGet = WM.prototype.get, wmSet = WM.prototype.set, wmHas = WM.prototype.has;
    const has = (m, k) => apply(wmHas, m, [k]), get = (m, k) => apply(wmGet, m, [k]), put = (m, k, v) => apply(wmSet, m, [k, v]);
    const desc = (proto, name) => Object.getOwnPropertyDescriptor(proto, name);
    const N = Node.prototype, E = Element.prototype, S = CSSStyleDeclaration.prototype;
    const localGet = desc(E, 'localName').get, connectedGet = desc(N, 'isConnected').get, contains = N.contains, rootOf = N.getRootNode;
    const setProperty = S.setProperty, getPropertyValue = S.getPropertyValue, removeProperty = S.removeProperty;
    const addListener = ET.prototype.addEventListener;
    const perf = performance, perfNow = Performance.prototype.now, later = setTimeout, micro = queueMicrotask;
    const theDocument = document;
    const createElement = Document.prototype.createElement;
    // A style declaration nothing else sees: what the style system
    // makes of a property name and of a value.
    let scratchStyle = null;
    const scratch = () => scratchStyle || (scratchStyle = apply(createElement, theDocument, ['div']).style);
    const illegal = () => new TE('Illegal invocation');
    const isObject = v => v !== null && (typeof v === 'object' || typeof v === 'function');
    const isElement = v => { if (!isObject(v)) return false; try { apply(localGet, v, []); return true; } catch (e) { return false; } };
    let protos = null;

    // ----- time -----

    // The time of the frame being run, else the clock.
    let frameTime = null, lastTime = 0;
    function documentTime() {
        if (frameTime !== null) return frameTime;
        const now = apply(perfNow, perf, []);
        if (now > lastTime) lastTime = now;
        return lastTime;
    }
    const timelines = new WM();
    function timelineOf(o) { if (!isObject(o) || !has(timelines, o)) throw illegal(); return get(timelines, o); }
    function makeTimeline(proto, origin) { const t = Object.create(proto); put(timelines, t, { origin }); return t; }
    const timelineTime = t => t === null ? null : documentTime() - get(timelines, t).origin;
    let defaultTimeline = null;
    const documentTimeline = () => defaultTimeline || (defaultTimeline = makeTimeline(protos.DocumentTimeline, 0));

    // ----- easing functions (css-easing) -----

    const NUMBER = /^[+-]?(\d*\.\d+|\d+)(e[+-]?\d+)?$/;
    const number = text => NUMBER.test(text) ? Number(text) : null;
    function bezier(x1, y1, x2, y2, text) {
        const cx = 3 * x1, bx = 3 * (x2 - x1) - cx, ax = 1 - cx - bx;
        const cy = 3 * y1, by = 3 * (y2 - y1) - cy, ay = 1 - cy - by;
        const xAt = t => ((ax * t + bx) * t + cx) * t, yAt = t => ((ay * t + by) * t + cy) * t, dxAt = t => (3 * ax * t + 2 * bx) * t + cx;
        const fn = x => {
            if (x < 0) {
                const slope = x1 > 0 ? y1 / x1 : (y1 === 0 && x2 > 0) ? y2 / x2 : (y1 === 0 && x2 === 0) ? 1 : 0;
                return slope * x;
            }
            if (x > 1) {
                const slope = x2 < 1 ? (y2 - 1) / (x2 - 1) : (y2 === 1 && x1 < 1) ? (y1 - 1) / (x1 - 1) : (y2 === 1 && x1 === 1) ? 1 : 0;
                return 1 + slope * (x - 1);
            }
            let t = x;
            for (let i = 0; i < 8; i++) {
                const d = xAt(t) - x;
                if (M.abs(d) < 1e-7) return yAt(t);
                const slope = dxAt(t);
                if (M.abs(slope) < 1e-6) break;
                t -= d / slope;
            }
            let lo = 0, hi = 1;
            t = x;
            for (let i = 0; i < 60 && lo < hi; i++) {
                const d = xAt(t);
                if (M.abs(d - x) < 1e-7) break;
                if (x > d) lo = t; else hi = t;
                t = (lo + hi) / 2;
            }
            return yAt(t);
        };
        return { text: text || 'cubic-bezier(' + x1 + ', ' + y1 + ', ' + x2 + ', ' + y2 + ')', fn };
    }
    function steps(count, position) {
        const jumps = position === 'jump-none' ? count - 1 : position === 'jump-both' ? count + 1 : count;
        const early = position === 'start' || position === 'jump-start' || position === 'jump-both';
        const fn = (p, before) => {
            let step = M.floor(p * count);
            if (early) step += 1;
            if (before && (p * count) % 1 === 0) step -= 1;
            if (p >= 0 && step < 0) step = 0;
            if (p <= 1 && step > jumps) step = jumps;
            return step / jumps;
        };
        const text = position === 'end' || position === 'jump-end' ? 'steps(' + count + ')' : 'steps(' + count + ', ' + position + ')';
        return { text, fn };
    }
    function linear(args) {
        const points = [];
        for (const stop of args.split(',')) {
            const parts = stop.trim().split(/\s+/);
            let output = null;
            const inputs = [];
            for (const part of parts) {
                if (part.endsWith('%')) { const v = number(part.slice(0, -1)); if (v === null) return null; inputs.push(v / 100); }
                else { const v = number(part); if (v === null || output !== null) return null; output = v; }
            }
            if (output === null || inputs.length > 2) return null;
            points.push({ output, input: inputs.length ? inputs[0] : null });
            if (inputs.length === 2) points.push({ output, input: inputs[1] });
        }
        if (points.length < 2) return null;
        if (points[0].input === null) points[0].input = 0;
        if (points[points.length - 1].input === null) points[points.length - 1].input = 1;
        let largest = -Infinity;
        for (const p of points) if (p.input !== null) { if (p.input < largest) p.input = largest; largest = p.input; }
        for (let i = 1; i < points.length - 1; i++) {
            if (points[i].input !== null) continue;
            let j = i;
            while (points[j].input === null) j++;
            const a = points[i - 1].input, b = points[j].input;
            for (let k = i; k < j; k++) points[k].input = a + (b - a) * (k - i + 1) / (j - i + 1);
            i = j;
        }
        const fn = p => {
            let at = 0;
            for (let i = 0; i < points.length; i++) if (points[i].input <= p) at = i;
            if (at === points.length - 1) at -= 1;
            const a = points[at], b = points[at + 1];
            if (a.input === b.input) return b.output;
            return a.output + (b.output - a.output) * (p - a.input) / (b.input - a.input);
        };
        return { text: 'linear(' + points.map(p => p.output + ' ' + +(p.input * 100).toFixed(6) + '%').join(', ') + ')', fn };
    }
    const LINEAR = { text: 'linear', fn: p => p };
    function parseEasing(value) {
        const text = value.trim().toLowerCase();
        switch (text) {
            case 'linear': return LINEAR;
            case 'ease': return bezier(0.25, 0.1, 0.25, 1, 'ease');
            case 'ease-in': return bezier(0.42, 0, 1, 1, 'ease-in');
            case 'ease-out': return bezier(0, 0, 0.58, 1, 'ease-out');
            case 'ease-in-out': return bezier(0.42, 0, 0.58, 1, 'ease-in-out');
            case 'step-start': return steps(1, 'start');
            case 'step-end': return steps(1, 'end');
        }
        const open = text.indexOf('(');
        if (open < 0 || !text.endsWith(')')) return null;
        const name = text.slice(0, open), args = text.slice(open + 1, -1);
        if (name === 'cubic-bezier') {
            const parts = args.split(',').map(p => number(p.trim()));
            if (parts.length !== 4 || parts.indexOf(null) >= 0 || parts[0] < 0 || parts[0] > 1 || parts[2] < 0 || parts[2] > 1) return null;
            return bezier(parts[0], parts[1], parts[2], parts[3]);
        }
        if (name === 'steps') {
            const parts = args.split(',').map(p => p.trim());
            if (parts.length < 1 || parts.length > 2 || !/^\+?\d+$/.test(parts[0])) return null;
            const count = Number(parts[0]), position = parts.length === 2 ? parts[1] : 'end';
            if (['start', 'end', 'jump-start', 'jump-end', 'jump-none', 'jump-both'].indexOf(position) < 0) return null;
            if (count < 1 || (position === 'jump-none' && count < 2)) return null;
            return steps(count, position);
        }
        if (name === 'linear') return linear(args);
        return null;
    }
    function easing(value, where) {
        const parsed = parseEasing(value);
        if (parsed === null) throw new TE(where + ": '" + value + "' is not a valid value for easing");
        return parsed;
    }

    // ----- effect timing -----

    const FILLS = ['none', 'forwards', 'backwards', 'both', 'auto'], DIRECTIONS = ['normal', 'reverse', 'alternate', 'alternate-reverse'];
    const COMPOSITES = ['replace', 'add', 'accumulate'];
    function finite(value, where) {
        const n = +value;
        if (n !== n || n === Infinity || n === -Infinity) throw new TE(where + ': The provided double value is non-finite.');
        return n;
    }
    function oneOf(value, list, type, where) {
        const text = String(value);
        if (list.indexOf(text) < 0) throw new TE(where + ": The provided value '" + text + "' is not a valid enum value of type " + type + '.');
        return text;
    }
    const TIMING = ['delay', 'direction', 'duration', 'easing', 'endDelay', 'fill', 'iterationStart', 'iterations'];
    const defaultTiming = () => ({ delay: 0, direction: 'normal', duration: 'auto', easing: 'linear', ease: LINEAR, endDelay: 0, fill: 'auto', iterationStart: 0, iterations: 1 });
    // Read the members of an `EffectTiming` dictionary that are present
    // (in WebIDL's order), check them, and only then change `timing`.
    function readTiming(timing, input, where) {
        const next = {};
        for (const name of TIMING) {
            const value = input[name];
            if (value === undefined) continue;
            switch (name) {
                case 'delay': case 'endDelay': next[name] = finite(value, where); break;
                case 'direction': next.direction = oneOf(value, DIRECTIONS, 'PlaybackDirection', where); break;
                case 'fill': next.fill = oneOf(value, FILLS, 'FillMode', where); break;
                case 'duration': next.duration = typeof value === 'number' ? value : String(value); break;
                case 'easing': next.easing = String(value); break;
                case 'iterationStart': next.iterationStart = finite(value, where); break;
                case 'iterations': next.iterations = +value; break;
            }
        }
        if ('iterationStart' in next && next.iterationStart < 0) throw new TE(where + ': iterationStart must be non-negative');
        if ('iterations' in next && !(next.iterations >= 0)) throw new TE(where + ': iterationCount must be non-negative');
        if ('duration' in next) {
            const d = next.duration;
            if (typeof d === 'number' ? !(d >= 0) : d !== 'auto') throw new TE(where + ": duration must be non-negative or auto");
        }
        if ('easing' in next) { next.ease = easing(next.easing, where); next.easing = next.ease.text; }
        for (const name in next) timing[name] = next[name];
    }
    function computeTiming(e) {
        const t = e.timing, s = e.anim;
        const duration = t.duration === 'auto' ? 0 : t.duration;
        const activeDuration = duration === 0 || t.iterations === 0 ? 0 : duration * t.iterations;
        const endTime = M.max(t.delay + activeDuration + t.endDelay, 0);
        const localTime = s === null ? null : currentTime(s);
        const fill = t.fill === 'auto' ? 'none' : t.fill;
        let phase = 'idle', active = null, progress = null, iteration = null;
        if (localTime !== null) {
            const backwards = s.rate < 0;
            const beforeActive = M.max(M.min(t.delay, endTime), 0), activeAfter = M.max(M.min(t.delay + activeDuration, endTime), 0);
            phase = localTime < beforeActive || (backwards && localTime === beforeActive) ? 'before'
                : localTime > activeAfter || (!backwards && localTime === activeAfter) ? 'after' : 'active';
            if (phase === 'before') { if (fill === 'backwards' || fill === 'both') active = M.max(localTime - t.delay, 0); }
            else if (phase === 'active') active = localTime - t.delay;
            else if (fill === 'forwards' || fill === 'both') active = M.max(M.min(localTime - t.delay, activeDuration), 0);
            if (active !== null) {
                let overall = duration === 0 ? (phase === 'before' ? 0 : t.iterations) : active / duration;
                overall += t.iterationStart;
                let simple = overall === Infinity ? t.iterationStart % 1 : overall % 1;
                if (simple === 0 && (phase === 'active' || phase === 'after') && active === activeDuration && t.iterations !== 0) simple = 1;
                iteration = phase === 'after' && t.iterations === Infinity ? Infinity : simple === 1 ? M.floor(overall) - 1 : M.floor(overall);
                let forwards = true;
                if (t.direction === 'reverse') forwards = false;
                else if (t.direction !== 'normal') {
                    const d = t.direction === 'alternate-reverse' ? iteration + 1 : iteration;
                    forwards = d === Infinity ? true : d % 2 === 0;
                }
                const directed = forwards ? simple : 1 - simple;
                progress = t.ease.fn(directed, (phase === 'before' && forwards) || (phase === 'after' && !forwards));
            }
        }
        return { duration, fill, activeDuration, endTime, localTime, phase, active, progress, iteration };
    }
    const endOf = s => s.effect === null ? 0 : computeTiming(s.effect).endTime;

    // ----- keyframes -----

    const supportedNames = new Map();
    function cssName(idl) {
        if (idl === 'offset' || idl === 'easing' || idl === 'composite' || idl === 'float') return null;
        let css;
        if (idl === 'cssFloat') css = 'float';
        else if (idl === 'cssOffset') css = 'offset';
        else if (idl.startsWith('--')) return idl.length > 2 ? idl : null;
        else if (idl.indexOf('-') >= 0) return null;
        else css = idl.replace(/[A-Z]/g, c => '-' + c.toLowerCase());
        let known = supportedNames.get(css);
        if (known === undefined) {
            apply(setProperty, scratch(), [css, 'initial']);
            known = apply(getPropertyValue, scratch(), [css]) !== '';
            apply(removeProperty, scratch(), [css]);
            supportedNames.set(css, known);
        }
        return known ? css : null;
    }
    function idlName(css) {
        if (css === 'float') return 'cssFloat';
        if (css === 'offset') return 'cssOffset';
        if (css.startsWith('--')) return css;
        return css.replace(/-([a-z])/g, (all, c) => c.toUpperCase());
    }
    // The value as the style system writes it; empty when it is not a
    // value of the property.
    function normalValue(css, value) {
        apply(removeProperty, scratch(), [css]);
        apply(setProperty, scratch(), [css, value]);
        const out = apply(getPropertyValue, scratch(), [css]);
        apply(removeProperty, scratch(), [css]);
        return out;
    }
    function sequence(value, each) {
        const out = [];
        const method = value[ITER];
        if (typeof method !== 'function') throw new TE('The provided value cannot be converted to a sequence.');
        const it = apply(method, value, []);
        for (;;) {
            const step = it.next();
            if (!isObject(step)) throw new TE('Iterator result is not an object');
            if (step.done) break;
            out.push(each(step.value));
        }
        return out;
    }
    const listOrOne = (value, each) => isObject(value) && value[ITER] !== undefined && value[ITER] !== null ? sequence(value, each) : [each(value)];
    const KF = 'Failed to process keyframes';
    const compositeOrAuto = v => oneOf(v, ['replace', 'add', 'accumulate', 'auto'], 'CompositeOperationOrAuto', KF);
    // "Process a keyframe-like object".
    function readKeyframe(input, lists) {
        const frame = { offset: lists ? [] : null, easing: lists ? [] : 'linear', composite: lists ? [] : 'auto', props: new Map() };
        if (input === null || input === undefined) return frame;
        const composite = input.composite, ease = input.easing, offset = input.offset;
        const toOffset = v => v === null || v === undefined ? null : finite(v, KF);
        if (lists) {
            if (composite !== undefined) frame.composite = listOrOne(composite, compositeOrAuto);
            if (ease !== undefined) frame.easing = listOrOne(ease, String);
            if (offset !== undefined) frame.offset = listOrOne(offset, toOffset);
        } else {
            if (composite !== undefined) frame.composite = compositeOrAuto(composite);
            if (ease !== undefined) frame.easing = String(ease);
            frame.offset = toOffset(offset);
        }
        const names = [];
        for (const name of Object.keys(input)) { const css = cssName(name); if (css !== null) names.push([name, css]); }
        names.sort(byName);
        for (const [name, css] of names) {
            const raw = input[name];
            frame.props.set(css, lists ? listOrOne(raw, String) : String(raw));
        }
        return frame;
    }
    // "Process a keyframes argument": the frames, with their easing
    // parsed and their values as the style system writes them.
    function processKeyframes(arg) {
        if (arg === null || arg === undefined) return [];
        if (!isObject(arg)) throw new TE(KF + ': Keyframes must be objects, or null or undefined');
        let frames = [];
        const unused = [];
        const method = arg[ITER];
        if (method !== undefined && method !== null) {
            frames = sequence(arg, item => {
                if (item !== null && item !== undefined && !isObject(item)) throw new TE(KF + ': Keyframes must be objects, or null or undefined');
                return readKeyframe(item, false);
            });
        } else {
            const indexed = readKeyframe(arg, true);
            for (const [css, values] of indexed.props) {
                const n = values.length;
                for (let i = 0; i < n; i++) frames.push({ at: n === 1 ? 1 : i / (n - 1), offset: null, easing: 'linear', composite: 'auto', props: new Map([[css, values[i]]]) });
            }
            frames.sort((a, b) => a.at - b.at);
            const merged = [];
            for (const frame of frames) {
                const last = merged[merged.length - 1];
                if (last !== undefined && last.at === frame.at) for (const [css, value] of frame.props) last.props.set(css, value);
                else merged.push(frame);
            }
            frames = merged;
            for (let i = 0; i < frames.length && i < indexed.offset.length; i++) frames[i].offset = indexed.offset[i];
            const easings = indexed.easing.length ? indexed.easing : ['linear'];
            for (let i = 0; i < frames.length; i++) frames[i].easing = easings[i % easings.length];
            for (let i = frames.length; i < easings.length; i++) unused.push(easings[i]);
            if (indexed.composite.length) for (let i = 0; i < frames.length; i++) frames[i].composite = indexed.composite[i % indexed.composite.length];
        }
        let previous = -Infinity;
        for (const frame of frames) {
            if (frame.offset === null) continue;
            if (frame.offset < 0 || frame.offset > 1) throw new TE(KF + ': Offsets must be null or in the range [0,1].');
            if (frame.offset < previous) throw new TE(KF + ': Offsets must be monotonically non-decreasing.');
            previous = frame.offset;
        }
        for (const frame of frames) {
            frame.easing = easing(frame.easing, KF).text;
            const props = new Map();
            for (const [css, raw] of frame.props) { const value = normalValue(css, raw); if (value !== '') props.set(css, value); }
            frame.props = props;
        }
        for (const text of unused) easing(text, KF);
        return frames;
    }
    function computedOffsets(frames) {
        const n = frames.length, out = frames.map(f => f.offset);
        if (n > 1 && out[0] === null) out[0] = 0;
        if (n > 0 && out[n - 1] === null) out[n - 1] = 1;
        for (let i = 1; i < n - 1; i++) {
            if (out[i] !== null) continue;
            let j = i;
            while (out[j] === null) j++;
            const a = out[i - 1], b = out[j];
            for (let k = i; k < j; k++) out[k] = a + (b - a) * (k - i + 1) / (j - i + 1);
            i = j;
        }
        return out;
    }

    // ----- effects -----

    const effects = new WM();
    function effectOf(o) { if (!isObject(o) || !has(effects, o)) throw illegal(); return get(effects, o); }
    function keyframeEffectOf(o) { const e = effectOf(o); if (!e.keyframe) throw illegal(); return e; }
    const PSEUDOS = ['before', 'after', 'marker', 'first-line', 'first-letter', 'placeholder', 'selection', 'backdrop', 'file-selector-button'];
    function pseudo(value, where) {
        if (value === null || value === undefined) return null;
        const text = String(value);
        const lower = text.toLowerCase();
        const name = lower.startsWith('::') ? lower.slice(2) : lower.startsWith(':') ? lower.slice(1) : null;
        const legacy = !lower.startsWith('::');
        if (name === null || PSEUDOS.indexOf(name) < 0 || (legacy && ['before', 'after', 'first-line', 'first-letter'].indexOf(name) < 0))
            throw new DOMException(where + ": A valid pseudo-selector must be null or start with ::.", 'SyntaxError');
        return '::' + name;
    }
    function target(value, where) {
        if (value === null || value === undefined) return null;
        if (!isElement(value)) throw new TE(where + ": parameter 1 is not of type 'Element'.");
        return value;
    }
    function makeEffect(proto, element, keyframes, options, where) {
        const e = { obj: null, keyframe: true, timing: defaultTiming(), anim: null, target: element, pseudo: null, composite: 'replace', frames: [] };
        if (options !== undefined && options !== null) {
            if (isObject(options)) {
                readTiming(e.timing, options, where);
                const composite = options.composite;
                if (composite !== undefined) e.composite = oneOf(composite, COMPOSITES, 'CompositeOperation', where);
                e.pseudo = pseudo(options.pseudoElement, where);
            } else readTiming(e.timing, { duration: +options }, where);
        }
        e.frames = processKeyframes(keyframes);
        e.obj = Object.create(proto);
        put(effects, e.obj, e);
        return e;
    }
    // Something about an effect changed: its animation's finished state
    // follows the new end time.
    function effectChanged(e) { if (e.anim !== null) { updateFinished(e.anim, false, false); touch(e.anim); } }

    // ----- animations -----

    const animations = new WM();
    function animationOf(o) { if (!isObject(o) || !has(animations, o)) throw illegal(); return get(animations, o); }
    // The animations that need a frame or that `getAnimations` returns.
    const tracked = new Set();
    let events = [], sequenceNumber = 0;
    function deferred() {
        const d = { promise: null, resolve: null, reject: null, settled: false };
        d.promise = new P((resolve, reject) => { d.resolve = resolve; d.reject = reject; });
        return d;
    }
    const timeOf = s => timelineTime(s.timeline);
    function currentTime(s) {
        if (s.hold !== null) return s.hold;
        const t = timeOf(s);
        if (t === null || s.start === null) return null;
        return (t - s.start) * s.rate + 0;
    }
    const effectiveRate = s => s.pendingRate !== null ? s.pendingRate : s.rate;
    function applyPendingRate(s) { if (s.pendingRate !== null) { s.rate = s.pendingRate; s.pendingRate = null; } }
    function playState(s) {
        const now = currentTime(s);
        if (now === null && s.start === null && s.task === null) return 'idle';
        if (s.task === 'pause' || (s.start === null && s.task !== 'play')) return 'paused';
        if (now !== null) {
            const rate = effectiveRate(s);
            if ((rate > 0 && now >= endOf(s)) || (rate < 0 && now <= 0)) return 'finished';
        }
        return 'running';
    }
    function resolveReady(s) { if (!s.ready.settled) { s.ready.settled = true; s.ready.resolve(s.obj); } }
    function queueEvent(s, type) {
        const timelineTime = timeOf(s);
        const event = makeEvent(protos.AnimationPlaybackEvent, type, { currentTime: type === 'cancel' ? null : currentTime(s), timelineTime });
        if (s.timeline !== null) events.push({ s, event, time: timelineTime });
        else later(() => { dispatchTrusted(s.obj, event); }, 0);
    }
    function finishNotification(s) {
        if (playState(s) !== 'finished') return;
        if (!s.finished.settled) { s.finished.settled = true; s.finished.resolve(s.obj); }
        queueEvent(s, 'finish');
        sync();
    }
    function updateFinished(s, didSeek, synchronously) {
        const t = timeOf(s);
        const unconstrained = didSeek ? currentTime(s) : (t === null || s.start === null ? null : (t - s.start) * s.rate);
        if (unconstrained !== null && s.start !== null && s.task === null) {
            if (s.rate > 0 && unconstrained >= endOf(s)) {
                const end = endOf(s);
                s.hold = didSeek ? unconstrained : s.previous === null ? end : M.max(s.previous, end);
            } else if (s.rate < 0 && unconstrained <= 0) {
                s.hold = didSeek ? unconstrained : s.previous === null ? 0 : M.min(s.previous, 0);
            } else if (s.rate !== 0 && t !== null) {
                if (didSeek && s.hold !== null) s.start = t - s.hold / s.rate;
                s.hold = null;
            }
        }
        s.previous = currentTime(s);
        const finished = playState(s) === 'finished';
        if (finished && !s.finished.settled) {
            if (synchronously) { s.finishToken = null; finishNotification(s); }
            else if (s.finishToken === null) {
                const token = s.finishToken = {};
                micro(() => { if (s.finishToken === token) { s.finishToken = null; finishNotification(s); } });
            }
        }
        if (!finished && s.finished.settled) s.finished = deferred();
    }
    function silentlySeek(s, seek) {
        if (seek === null) {
            if (currentTime(s) !== null) throw new TE("Failed to set the 'currentTime' property on 'Animation': currentTime may not be changed from resolved to unresolved");
            return;
        }
        const t = timeOf(s);
        if (s.hold !== null || s.start === null || t === null || s.rate === 0) s.hold = seek;
        else s.start = t - seek / s.rate;
        if (t === null) s.start = null;
        s.previous = null;
    }
    function seek(s, time) {
        silentlySeek(s, time);
        if (time === null) return;
        if (s.task === 'pause') {
            s.hold = time;
            applyPendingRate(s);
            s.start = null;
            s.task = null;
            resolveReady(s);
        }
        updateFinished(s, true, false);
    }
    function play(s, autoRewind) {
        const abortedPause = s.task === 'pause';
        let hasPendingReady = false;
        const rate = effectiveRate(s), now = currentTime(s);
        if (autoRewind && rate > 0 && (now === null || now < 0 || now >= endOf(s))) s.hold = 0;
        else if (autoRewind && rate < 0 && (now === null || now <= 0 || now > endOf(s))) {
            const end = endOf(s);
            if (end === Infinity) throw new DOMException("Failed to execute 'play' on 'Animation': Cannot play reversed Animation with infinite target effect end.", 'InvalidStateError');
            s.hold = end;
        } else if (rate === 0 && now === null) s.hold = 0;
        if (s.task !== null) { s.task = null; hasPendingReady = true; }
        if (s.hold === null && !abortedPause && s.pendingRate === null) return;
        if (s.hold !== null) s.start = null;
        if (!hasPendingReady) s.ready = deferred();
        s.task = 'play';
        updateFinished(s, false, false);
    }
    function pause(s) {
        if (s.task === 'pause' || playState(s) === 'paused') return;
        if (currentTime(s) === null) {
            if (s.rate >= 0) s.hold = 0;
            else {
                const end = endOf(s);
                if (end === Infinity) throw new DOMException("Failed to execute 'pause' on 'Animation': Cannot pause, Animation has infinite target effect end.", 'InvalidStateError');
                s.hold = end;
            }
        }
        let hasPendingReady = false;
        if (s.task === 'play') { s.task = null; hasPendingReady = true; }
        if (!hasPendingReady) s.ready = deferred();
        s.task = 'pause';
        updateFinished(s, false, false);
    }
    // A pending task whose animation is ready, at `readyTime`.
    function runTask(s, readyTime) {
        if (s.task === 'play') {
            if (s.hold !== null) {
                applyPendingRate(s);
                s.start = s.rate === 0 ? readyTime : readyTime - s.hold / s.rate;
                if (s.rate !== 0) s.hold = null;
            } else if (s.start !== null && s.pendingRate !== null) {
                const toMatch = (readyTime - s.start) * s.rate;
                applyPendingRate(s);
                if (s.rate === 0) { s.hold = toMatch; s.start = readyTime; } else s.start = readyTime - toMatch / s.rate;
            }
        } else {
            if (s.start !== null && s.hold === null) s.hold = (readyTime - s.start) * s.rate;
            applyPendingRate(s);
            s.start = null;
        }
        s.task = null;
        resolveReady(s);
        updateFinished(s, false, false);
    }
    function finish(s) {
        const rate = effectiveRate(s);
        if (rate === 0) throw new DOMException("Failed to execute 'finish' on 'Animation': Cannot finish Animation with a playbackRate of 0.", 'InvalidStateError');
        if (rate > 0 && endOf(s) === Infinity) throw new DOMException("Failed to execute 'finish' on 'Animation': Cannot finish Animation with an infinite target effect end.", 'InvalidStateError');
        applyPendingRate(s);
        const limit = s.rate > 0 ? endOf(s) : 0;
        silentlySeek(s, limit);
        const t = timeOf(s);
        if (s.start === null && t !== null) s.start = t - limit / s.rate;
        if (s.task === 'pause' && s.start !== null) { s.hold = null; s.task = null; resolveReady(s); }
        if (s.task === 'play' && s.start !== null) { s.task = null; resolveReady(s); }
        updateFinished(s, true, true);
    }
    function abort(d) {
        if (d.settled) return;
        d.settled = true;
        d.promise.catch(() => {});
        d.reject(new DOMException('The user aborted a request.', 'AbortError'));
    }
    function cancel(s) {
        if (playState(s) !== 'idle') {
            s.task = null;
            applyPendingRate(s);
            abort(s.ready);
            s.ready = deferred();
            resolveReady(s);
            abort(s.finished);
            s.finished = deferred();
            queueEvent(s, 'cancel');
        }
        s.hold = null;
        s.start = null;
    }
    function setEffect(s, e) {
        if (s.effect === e) return;
        if (s.effect !== null) s.effect.anim = null;
        if (e !== null && e.anim !== null) { const other = e.anim; setEffect(other, null); touch(other); }
        s.effect = e;
        if (e !== null) e.anim = s;
        updateFinished(s, false, false);
    }
    function makeAnimation(proto, e, timeline) {
        const obj = Object.setPrototypeOf(new ET(), proto);
        const s = {
            obj, order: ++sequenceNumber, id: '', effect: null, timeline, start: null, hold: null, rate: 1, pendingRate: null, task: null,
            ready: deferred(), finished: deferred(), finishToken: null, previous: null, replaceState: 'active', handlers: {},
        };
        resolveReady(s);
        put(animations, obj, s);
        setEffect(s, e);
        return s;
    }
    function inEffectOrCurrent(s) {
        if (s.effect === null || s.replaceState === 'removed') return false;
        const c = computeTiming(s.effect);
        if (c.active !== null) return true;
        return (c.phase === 'before' && s.rate > 0) || (c.phase === 'after' && s.rate < 0) || (c.phase === 'active' && playState(s) !== 'finished');
    }
    function needsFrame(s) {
        if (s.timeline === null) return false;
        if (s.task !== null) return true;
        return s.rate !== 0 && playState(s) === 'running';
    }
    // Keep what needs a frame or is relevant, and tell the host whether
    // a frame is needed.
    function sync() {
        let frame = events.length > 0;
        for (const s of tracked) {
            const wants = needsFrame(s);
            if (wants) frame = true;
            else if (!inEffectOrCurrent(s)) tracked.delete(s);
        }
        setNeedsFrame(frame);
    }
    function touch(s) { tracked.add(s); sync(); }
    function properties(e) { const out = new Set(); for (const frame of e.frames) for (const css of frame.props.keys()) out.add(css); return out; }
    // "Remove replaced animations".
    function removeReplaced() {
        const live = [];
        for (const s of tracked) {
            if (s.replaceState === 'removed' || s.effect === null || s.effect.target === null || computeTiming(s.effect).active === null) continue;
            live.push(s);
        }
        live.sort((a, b) => a.order - b.order);
        for (let i = 0; i < live.length; i++) {
            const s = live[i];
            if (s.replaceState !== 'active' || s.timeline === null || playState(s) !== 'finished') continue;
            if (!apply(connectedGet, s.effect.target, [])) continue;
            const mine = properties(s.effect);
            for (let j = i + 1; j < live.length && mine.size > 0; j++) {
                const other = live[j];
                if (other.replaceState === 'removed' || other.effect.target !== s.effect.target || other.effect.pseudo !== s.effect.pseudo) continue;
                for (const css of properties(other.effect)) mine.delete(css);
            }
            if (mine.size > 0 || properties(s.effect).size === 0) continue;
            s.replaceState = 'removed';
            queueEvent(s, 'remove');
        }
    }
    function update(time) {
        frameTime = M.max(time, lastTime);
        lastTime = frameTime;
        for (const s of Array.from(tracked)) {
            if (s.timeline === null) continue;
            if (s.task !== null) runTask(s, timeOf(s));
            else updateFinished(s, false, false);
        }
        removeReplaced();
    }
    function send() {
        const batch = events;
        events = [];
        batch.sort((a, b) => (a.time === b.time ? 0 : a.time === null ? -1 : b.time === null ? 1 : a.time - b.time) || a.s.order - b.s.order);
        for (const entry of batch) dispatchTrusted(entry.s.obj, entry.event);
        sync();
    }
    function end() { frameTime = null; sync(); }
    function animationsOf(root, subtree, wholeTree) {
        const out = [];
        for (const s of tracked) {
            if (!inEffectOrCurrent(s)) continue;
            const el = s.effect.target;
            if (el === null) continue;
            if (wholeTree) { if (apply(rootOf, el, []) !== root) continue; }
            else if (el === root) { if (s.effect.pseudo !== null && !subtree) continue; }
            else if (!subtree || !apply(contains, root, [el])) continue;
            out.push(s);
        }
        out.sort((a, b) => a.order - b.order);
        return out.map(s => s.obj);
    }

    // ----- the interfaces -----

    const out = [];
    const getter = (i, name, f) => out.push([i, name, f, undefined, undefined, 0, true]);
    const both = (i, name, f, set) => out.push([i, name, f, set, undefined, 0, true]);
    const method = (i, name, length, f) => out.push([i, name, undefined, undefined, f, length, true]);
    const protoFor = (newTarget, name) => {
        if (typeof newTarget !== 'function') throw new TE("Failed to construct '" + name + "': Please use the 'new' operator, this DOM object constructor cannot be called as a function.");
        const p = newTarget.prototype;
        return isObject(p) ? p : protos[name];
    };
    const nullableTime = (value, where) => value === null || value === undefined ? null : finite(value, where);
    const byName = (a, b) => a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0;
    // An event handler IDL attribute: a listener added when the handler
    // is first set, which calls whatever the handler then is.
    function handlerListener(h) {
        return function (event) {
            const f = h.value;
            if (typeof f !== 'function') return;
            if (apply(f, this, [event]) === false) event.preventDefault();
        };
    }
    function getHandler(type) {
        return function () { const h = animationOf(this).handlers[type]; return h === undefined ? null : h.value; };
    }
    function setHandler(type) {
        return function (value) {
            const s = animationOf(this);
            const handler = isObject(value) ? value : null;
            const h = s.handlers[type];
            if (h !== undefined) { h.value = handler; return; }
            if (handler === null) return;
            const made = s.handlers[type] = { value: handler };
            apply(addListener, this, [type, handlerListener(made)]);
        };
    }
    function handlerAttribute(type) { both('Animation', 'on' + type, getHandler(type), setHandler(type)); }
    function keyframeObject(frame, computedOffset) {
        const o = { offset: frame.offset, computedOffset, easing: frame.easing, composite: frame.composite };
        const names = [];
        for (const [css, value] of frame.props) names.push([idlName(css), value]);
        names.sort(byName);
        for (const [name, value] of names) o[name] = value;
        return o;
    }

    getter('AnimationTimeline', 'currentTime', function () { return timelineTime((timelineOf(this), this)); });
    getter('AnimationTimeline', 'duration', function () { timelineOf(this); return null; });
    method('AnimationTimeline', 'play', 0, function (effect) {
        timelineOf(this);
        const e = effect === undefined || effect === null ? null : effectOf(effect);
        const s = makeAnimation(protos.Animation, e, this);
        play(s, true);
        touch(s);
        return s.obj;
    });
    function constructDocumentTimeline(options) {
        const proto = protoFor(this, 'DocumentTimeline');
        let origin = 0;
        if (options !== undefined && options !== null) {
            if (!isObject(options)) throw new TE("Failed to construct 'DocumentTimeline': The provided value is not of type 'DocumentTimelineOptions'.");
            const value = options.originTime;
            if (value !== undefined) origin = finite(value, "Failed to construct 'DocumentTimeline'");
        }
        return makeTimeline(proto, origin);
    }

    method('AnimationEffect', 'getTiming', 0, function () {
        const t = effectOf(this).timing;
        return { delay: t.delay, direction: t.direction, duration: t.duration, easing: t.easing, endDelay: t.endDelay, fill: t.fill, iterationStart: t.iterationStart, iterations: t.iterations };
    });
    method('AnimationEffect', 'getComputedTiming', 0, function () {
        const e = effectOf(this), t = e.timing, c = computeTiming(e);
        return {
            delay: t.delay, direction: t.direction, duration: c.duration, easing: t.easing, endDelay: t.endDelay, fill: c.fill, iterationStart: t.iterationStart, iterations: t.iterations,
            activeDuration: c.activeDuration, currentIteration: c.iteration, endTime: c.endTime, localTime: c.localTime, progress: c.progress,
        };
    });
    method('AnimationEffect', 'updateTiming', 0, function (timing) {
        const e = effectOf(this);
        if (timing === undefined || timing === null) return;
        if (!isObject(timing)) throw new TE("Failed to execute 'updateTiming' on 'AnimationEffect': The provided value is not of type 'OptionalEffectTiming'.");
        readTiming(e.timing, timing, "Failed to execute 'updateTiming' on 'AnimationEffect'");
        effectChanged(e);
    });
    function constructKeyframeEffect(first, keyframes, options) {
        const where = "Failed to construct 'KeyframeEffect'";
        const proto = protoFor(this, 'KeyframeEffect');
        if (arguments.length === 0) throw new TE(where + ': 1 argument required, but only 0 present.');
        if (arguments.length === 1 && isObject(first) && has(effects, first) && get(effects, first).keyframe) {
            const source = get(effects, first);
            const e = { obj: Object.create(proto), keyframe: true, timing: Object.assign({}, source.timing), anim: null, target: source.target, pseudo: source.pseudo, composite: source.composite,
                frames: source.frames.map(f => ({ offset: f.offset, easing: f.easing, composite: f.composite, props: new Map(f.props) })) };
            put(effects, e.obj, e);
            return e.obj;
        }
        if (arguments.length < 2) throw new TE(where + ': 2 arguments required, but only 1 present.');
        return makeEffect(proto, target(first, where), keyframes, options, where).obj;
    }
    both('KeyframeEffect', 'target', function () { return keyframeEffectOf(this).target; }, function (value) {
        const e = keyframeEffectOf(this);
        e.target = target(value, "Failed to set the 'target' property on 'KeyframeEffect'");
        effectChanged(e);
    });
    both('KeyframeEffect', 'pseudoElement', function () { return keyframeEffectOf(this).pseudo; }, function (value) {
        const e = keyframeEffectOf(this);
        e.pseudo = pseudo(value, "Failed to set the 'pseudoElement' property on 'KeyframeEffect'");
        effectChanged(e);
    });
    both('KeyframeEffect', 'composite', function () { return keyframeEffectOf(this).composite; }, function (value) {
        const e = keyframeEffectOf(this);
        const text = String(value);
        if (COMPOSITES.indexOf(text) >= 0) e.composite = text;
    });
    method('KeyframeEffect', 'getKeyframes', 0, function () {
        const e = keyframeEffectOf(this), offsets = computedOffsets(e.frames);
        const list = [];
        for (let i = 0; i < e.frames.length; i++) list.push(keyframeObject(e.frames[i], offsets[i]));
        return list;
    });
    method('KeyframeEffect', 'setKeyframes', 1, function (keyframes) {
        const e = keyframeEffectOf(this);
        if (arguments.length === 0) throw new TE("Failed to execute 'setKeyframes' on 'KeyframeEffect': 1 argument required, but only 0 present.");
        e.frames = processKeyframes(keyframes);
        effectChanged(e);
    });

    function constructAnimation(effect, timeline) {
        const where = "Failed to construct 'Animation'";
        const proto = protoFor(this, 'Animation');
        const e = effect === undefined || effect === null ? null : isObject(effect) && has(effects, effect) ? get(effects, effect) : null;
        if (e === null && effect !== undefined && effect !== null) throw new TE(where + ": parameter 1 is not of type 'AnimationEffect'.");
        let t;
        if (timeline === undefined) t = documentTimeline();
        else if (timeline === null) t = null;
        else if (isObject(timeline) && has(timelines, timeline)) t = timeline;
        else throw new TE(where + ": parameter 2 is not of type 'AnimationTimeline'.");
        const s = makeAnimation(proto, e, t);
        touch(s);
        return s.obj;
    }
    const A = 'Animation';
    both(A, 'id', function () { return animationOf(this).id; }, function (value) { animationOf(this).id = String(value); });
    both(A, 'effect', function () { const e = animationOf(this).effect; return e === null ? null : e.obj; }, function (value) {
        const s = animationOf(this);
        let e = null;
        if (value !== null && value !== undefined) {
            if (!isObject(value) || !has(effects, value)) throw new TE("Failed to set the 'effect' property on 'Animation': Failed to convert value to 'AnimationEffect'.");
            e = get(effects, value);
        }
        setEffect(s, e);
        touch(s);
    });
    both(A, 'timeline', function () { return animationOf(this).timeline; }, function (value) {
        const s = animationOf(this);
        let t = null;
        if (value !== null && value !== undefined) {
            if (!isObject(value) || !has(timelines, value)) throw new TE("Failed to set the 'timeline' property on 'Animation': Failed to convert value to 'AnimationTimeline'.");
            t = value;
        }
        if (s.timeline === t) return;
        s.timeline = t;
        if (s.start !== null) s.hold = null;
        updateFinished(s, false, false);
        touch(s);
    });
    both(A, 'startTime', function () { return animationOf(this).start; }, function (value) {
        const s = animationOf(this);
        const start = nullableTime(value, "Failed to set the 'startTime' property on 'Animation'");
        const t = timeOf(s);
        if (t === null && start !== null) s.hold = null;
        const previous = currentTime(s);
        applyPendingRate(s);
        s.start = start;
        if (start !== null) { if (s.rate !== 0) s.hold = null; } else s.hold = previous;
        if (s.task !== null) { s.task = null; resolveReady(s); }
        updateFinished(s, true, false);
        touch(s);
    });
    both(A, 'currentTime', function () { return currentTime(animationOf(this)); }, function (value) {
        const s = animationOf(this);
        seek(s, nullableTime(value, "Failed to set the 'currentTime' property on 'Animation'"));
        touch(s);
    });
    both(A, 'playbackRate', function () { return animationOf(this).rate; }, function (value) {
        const s = animationOf(this);
        const rate = finite(value, "Failed to set the 'playbackRate' property on 'Animation'");
        s.pendingRate = null;
        const previous = currentTime(s);
        s.rate = rate;
        if (previous !== null) seek(s, previous);
        touch(s);
    });
    getter(A, 'playState', function () { return playState(animationOf(this)); });
    getter(A, 'replaceState', function () { return animationOf(this).replaceState; });
    getter(A, 'pending', function () { return animationOf(this).task !== null; });
    getter(A, 'ready', function () { return animationOf(this).ready.promise; });
    getter(A, 'finished', function () { return animationOf(this).finished.promise; });
    handlerAttribute('finish');
    handlerAttribute('cancel');
    handlerAttribute('remove');
    method(A, 'cancel', 0, function () { const s = animationOf(this); cancel(s); touch(s); });
    method(A, 'finish', 0, function () { const s = animationOf(this); finish(s); touch(s); });
    method(A, 'play', 0, function () { const s = animationOf(this); play(s, true); touch(s); });
    method(A, 'pause', 0, function () { const s = animationOf(this); pause(s); touch(s); });
    method(A, 'updatePlaybackRate', 1, function (value) {
        const s = animationOf(this), where = "Failed to execute 'updatePlaybackRate' on 'Animation'";
        if (arguments.length === 0) throw new TE(where + ': 1 argument required, but only 0 present.');
        const rate = finite(value, where);
        const previous = playState(s);
        s.pendingRate = rate;
        if (s.task !== null) { touch(s); return; }
        if (previous === 'idle' || previous === 'paused') applyPendingRate(s);
        else if (previous === 'finished') {
            const t = timeOf(s);
            const unconstrained = t === null || s.start === null ? null : (t - s.start) * s.rate;
            s.start = unconstrained === null ? null : rate === 0 ? t : t - unconstrained / rate;
            applyPendingRate(s);
            updateFinished(s, false, false);
        } else play(s, false);
        touch(s);
    });
    method(A, 'reverse', 0, function () {
        const s = animationOf(this);
        if (s.timeline === null) throw new DOMException("Failed to execute 'reverse' on 'Animation': Cannot reverse an animation with no active timeline.", 'InvalidStateError');
        const original = s.pendingRate;
        s.pendingRate = -effectiveRate(s);
        try { play(s, true); } catch (e) { s.pendingRate = original; throw e; }
        touch(s);
    });
    method(A, 'persist', 0, function () { const s = animationOf(this); s.replaceState = 'persisted'; touch(s); });
    method(A, 'commitStyles', 0, function () {
        const s = animationOf(this), where = "Failed to execute 'commitStyles' on 'Animation'";
        const e = s.effect;
        if (e === null || e.target === null) return;
        if (e.pseudo !== null) throw new DOMException(where + ': Target is a pseudo-element.', 'NoModificationAllowedError');
        if (!apply(connectedGet, e.target, [])) throw new DOMException(where + ': Target element is not rendered.', 'InvalidStateError');
    });

    const eventField = name => function () {
        const value = eventValue(this);
        if (!isObject(value) || !('timelineTime' in value)) throw illegal();
        return value[name];
    };
    getter('AnimationPlaybackEvent', 'currentTime', eventField('currentTime'));
    getter('AnimationPlaybackEvent', 'timelineTime', eventField('timelineTime'));
    function constructPlaybackEvent(type, init) {
        const where = "Failed to construct 'AnimationPlaybackEvent'";
        const proto = protoFor(this, 'AnimationPlaybackEvent');
        if (arguments.length === 0) throw new TE(where + ': 1 argument required, but only 0 present.');
        const value = { currentTime: null, timelineTime: null };
        if (init !== undefined && init !== null) {
            if (!isObject(init)) throw new TE(where + ": The provided value is not of type 'AnimationPlaybackEventInit'.");
            value.currentTime = nullableTime(init.currentTime, where);
            value.timelineTime = nullableTime(init.timelineTime, where);
        }
        return constructEvent(proto, type, init, value);
    }

    getter('Document', 'timeline', function () { if (this !== theDocument) throw illegal(); return documentTimeline(); });
    method('Document', 'getAnimations', 0, function () { if (this !== theDocument) throw illegal(); return animationsOf(this, true, true); });
    if (typeof ShadowRoot === 'function') method('ShadowRoot', 'getAnimations', 0, function () { apply(rootOf, this, []); return animationsOf(this, true, true); });
    method('Element', 'animate', 1, function (keyframes, options) {
        const where = "Failed to execute 'animate' on 'Element'";
        if (!isElement(this)) throw illegal();
        if (arguments.length === 0) throw new TE(where + ': 1 argument required, but only 0 present.');
        const e = makeEffect(protos.KeyframeEffect, this, keyframes, options, where);
        let id = '', timeline = documentTimeline();
        if (isObject(options)) {
            const givenId = options.id, givenTimeline = options.timeline;
            if (givenId !== undefined) id = String(givenId);
            if (givenTimeline === null) timeline = null;
            else if (givenTimeline !== undefined) {
                if (!isObject(givenTimeline) || !has(timelines, givenTimeline)) throw new TE(where + ": Failed to read the 'timeline' property from 'KeyframeAnimationOptions': Failed to convert value to 'AnimationTimeline'.");
                timeline = givenTimeline;
            }
        }
        const s = makeAnimation(protos.Animation, e, timeline);
        s.id = id;
        play(s, true);
        touch(s);
        return s.obj;
    });
    method('Element', 'getAnimations', 0, function (options) {
        if (!isElement(this)) throw illegal();
        let subtree = false;
        if (options !== undefined && options !== null) {
            if (!isObject(options)) throw new TE("Failed to execute 'getAnimations' on 'Element': The provided value is not of type 'GetAnimationsOptions'.");
            subtree = !!options.subtree;
        }
        return animationsOf(this, subtree, false);
    });

    return {
        entries: out,
        constructors: { DocumentTimeline: constructDocumentTimeline, KeyframeEffect: constructKeyframeEffect, Animation: constructAnimation, AnimationPlaybackEvent: constructPlaybackEvent },
        init: given => { protos = given; },
        update, send, end,
    };
})"#;

type Native = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;

fn trampoline(this: &JsValue, args: &[JsValue], function: &JsObject, context: &mut Context) -> JsResult<JsValue> {
    function.call(this, args, context)
}

fn object_arg(args: &[JsValue], at: usize) -> JsResult<JsObject> {
    args.get_or_undefined(at).as_object().ok_or_else(|| JsNativeError::typ().with_message("Illegal invocation").into())
}

/// `makeEvent(proto, type, value)`: a trusted event of the class.
fn make_event(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let proto = object_arg(args, 0)?;
    let kind = args.get_or_undefined(1).to_string(context)?.to_std_string_escaped();
    Ok(crate::events::trusted_event_with_value(&kind, proto, args.get_or_undefined(2).clone(), context)?.into())
}

/// `constructEvent(proto, type, init, value)`: `new X(type, init)`.
fn construct_event(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let proto = object_arg(args, 0)?;
    let given = [args.get_or_undefined(1).clone(), args.get_or_undefined(2).clone()];
    Ok(crate::events::constructed_event_with_value(&given, proto, args.get_or_undefined(3).clone(), context)?.into())
}

fn event_value(_: &JsValue, args: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(crate::events::event_value(args.get_or_undefined(0)).unwrap_or_default())
}

/// `dispatchTrusted(target, event)`: dispatch without clearing
/// `isTrusted`, as the user agent's own events are.
fn dispatch_trusted(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let target = object_arg(args, 0)?;
    let event = object_arg(args, 1)?;
    crate::events::dispatch_at_object(&event, &target, context)?;
    Ok(JsValue::undefined())
}

fn set_needs_frame(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let Some(shared) = context.get_data::<SharedAnimations>() {
        shared.needs_frame.set(args.get_or_undefined(0).to_boolean());
    }
    Ok(JsValue::undefined())
}

/// Register the interfaces and members; after the element interfaces,
/// `Event`, `EventTarget`, `DOMException` and `CSSStyleDeclaration`.
pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    let shared = match context.get_data::<SharedAnimations>().cloned() {
        Some(shared) => shared,
        None => {
            let shared = SharedAnimations::default();
            context.insert_data(shared.clone());
            shared
        }
    };
    let global = context.global_object();
    let mut given = vec![global.get(js_string!("DOMException"), context)?];
    let natives: [Native; 5] = [make_event, construct_event, event_value, dispatch_trusted, set_needs_frame];
    for native in natives {
        let function: JsObject = FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(native)).build().into();
        given.push(function.into());
    }
    let factory = context.eval(Source::from_bytes(SOURCE.as_bytes()))?;
    let Some(made) = factory.as_object().map(|f| f.call(&JsValue::undefined(), &given, context)).transpose()?.and_then(|v| v.as_object()) else {
        return Ok(());
    };
    let Some(constructors) = made.get(js_string!("constructors"), context)?.as_object() else { return Ok(()) };
    let construct = |name: &str, context: &mut Context| -> JsResult<Option<NativeFunction>> {
        Ok(constructors.get(JsString::from(name), context)?.as_object().map(|f| NativeFunction::from_copy_closure_with_captures(trampoline, f)))
    };
    let event_target = crate::members::interface_pair("EventTarget", context)?;
    let event = crate::members::interface_pair("Event", context)?;
    let protos = ObjectInitializer::new(context).build();
    let keep = |name: &str, proto: JsObject, context: &mut Context| protos.create_data_property_or_throw(JsString::from(name), proto, context).map(|_| ());

    let timeline = crate::window::interface("AnimationTimeline", None, context)?;
    keep("AnimationTimeline", timeline, context)?;
    let timeline_pair = crate::members::interface_pair("AnimationTimeline", context)?;
    if let Some(f) = construct("DocumentTimeline", context)? {
        let proto = crate::window::interface_with("DocumentTimeline", timeline_pair, f, context)?;
        keep("DocumentTimeline", proto, context)?;
    }
    let effect = crate::window::interface("AnimationEffect", None, context)?;
    keep("AnimationEffect", effect, context)?;
    let effect_pair = crate::members::interface_pair("AnimationEffect", context)?;
    if let Some(f) = construct("KeyframeEffect", context)? {
        let proto = crate::window::interface_with("KeyframeEffect", effect_pair, f, context)?;
        keep("KeyframeEffect", proto, context)?;
    }
    if let Some(f) = construct("Animation", context)? {
        let proto = crate::window::interface_with("Animation", event_target, f, context)?;
        keep("Animation", proto, context)?;
    }
    if let Some(f) = construct("AnimationPlaybackEvent", context)? {
        let proto = crate::window::interface_with("AnimationPlaybackEvent", event, f, context)?;
        keep("AnimationPlaybackEvent", proto, context)?;
    }
    if let Some(init) = made.get(js_string!("init"), context)?.as_object() {
        init.call(&JsValue::undefined(), &[protos.into()], context)?;
    }
    *shared.update.borrow_mut() = made.get(js_string!("update"), context)?.as_object();
    *shared.send.borrow_mut() = made.get(js_string!("send"), context)?.as_object();
    *shared.end.borrow_mut() = made.get(js_string!("end"), context)?.as_object();
    let Some(entries) = made.get(js_string!("entries"), context)?.as_object() else { return Ok(()) };
    crate::members::install(&entries, context)
}
