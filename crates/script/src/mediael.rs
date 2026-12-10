//! `HTMLMediaElement`, `HTMLVideoElement`, `MediaError`, `TimeRanges`,
//! `TextTrackList` (HTML §4.8.11), for an engine that decodes no audio
//! or video format: every state and member is there, `canPlayType`
//! answers the empty string, the resource selection algorithm ends at
//! "no supported source" (`MEDIA_ERR_SRC_NOT_SUPPORTED`, the `error`
//! event), and `play()` is rejected with a `NotSupportedError`, as the
//! standard has it for a resource a browser cannot play.
//!
//! The state of an element is made when a script first touches one of
//! these members (an element whose `src` nobody touches fires nothing).

use boa_engine::{Context, JsResult, JsValue, Source, js_string};

const SOURCE: &str = r#"(function (DOMException) {
    'use strict';
    const TE = TypeError, apply = Reflect.apply, WM = WeakMap;
    const wmGet = WM.prototype.get, wmSet = WM.prototype.set, wmHas = WM.prototype.has;
    const desc = (proto, name) => Object.getOwnPropertyDescriptor(proto, name);
    const E = Element.prototype, N = Node.prototype;
    const getAttribute = E.getAttribute, setAttribute = E.setAttribute, hasAttribute = E.hasAttribute, removeAttribute = E.removeAttribute;
    const localGet = desc(E, 'localName').get, nsGet = desc(E, 'namespaceURI').get, baseGet = desc(N, 'baseURI').get;
    const firstGet = desc(N, 'firstChild').get, nextGet = desc(N, 'nextSibling').get, typeGet = desc(N, 'nodeType').get;
    const dispatch = EventTarget.prototype.dispatchEvent, Ev = Event, later = setTimeout, P = Promise, U = URL;
    const HTML = 'http://www.w3.org/1999/xhtml';
    const states = new WM();
    function media(el, video) {
        let local;
        try { local = apply(localGet, el, []); } catch (e) { throw new TE('Illegal invocation'); }
        if (apply(nsGet, el, []) !== HTML || (local !== 'video' && (video || local !== 'audio'))) throw new TE('Illegal invocation');
        if (apply(wmHas, states, [el])) return apply(wmGet, states, [el]);
        const s = {
            el, error: null, networkState: 0, readyState: 0, paused: true, pending: [], currentSrc: '', srcObject: null, volume: 1, muted: apply(hasAttribute, el, ['muted']),
            defaultPlaybackRate: 1, playbackRate: 1, preservesPitch: true, defaultTime: 0, generation: 0, tracks: null, selecting: false,
        };
        apply(wmSet, states, [el, s]);
        // What the element had before a script looked: its `src` or
        // `<source>` children start the selection, as when it was made.
        if (apply(hasAttribute, el, ['src']) || hasSource(el)) select(s);
        return s;
    }
    function hasSource(el) {
        for (let c = apply(firstGet, el, []); c !== null; c = apply(nextGet, c, []))
            if (apply(typeGet, c, []) === 1 && apply(localGet, c, []) === 'source' && apply(nsGet, c, []) === HTML) return true;
        return false;
    }
    const fire = (target, name) => { try { apply(dispatch, target, [new Ev(name)]); } catch (e) { later(() => { throw e; }, 0); } };
    const queue = (s, name, generation) => later(() => { if (generation === undefined || generation === s.generation) fire(s.el, name); }, 0);
    function resolve(el, raw) { try { return new U(raw, apply(baseGet, el, [])).href; } catch (e) { return null; } }
    function reject(s, name, message) {
        const pending = s.pending; s.pending = [];
        for (const p of pending) p.reject(new DOMException(message, name));
    }
    // The resource selection algorithm (§4.8.11.5), for an engine with no
    // decoders: every candidate ends as "not supported".
    function select(s) {
        s.networkState = 3;
        s.selecting = true;
        const generation = s.generation;
        P.resolve().then(() => {
            if (generation !== s.generation) return;
            s.selecting = false;
            const el = s.el;
            const src = apply(getAttribute, el, ['src']);
            if (s.srcObject === null && src === null && !hasSource(el)) { s.networkState = 0; return; }
            s.networkState = 2;
            queue(s, 'loadstart', generation);
            if (src !== null || s.srcObject !== null) {
                if (src !== null && src !== '') { const url = resolve(el, src); if (url !== null) s.currentSrc = url; }
                later(() => {
                    if (generation !== s.generation) return;
                    s.error = makeError(4, src === '' ? 'MEDIA_ELEMENT_ERROR: Empty src attribute' : 'MEDIA_ELEMENT_ERROR: Format error');
                    s.networkState = 3;
                    fire(el, 'error');
                    reject(s, 'NotSupportedError', 'The element has no supported sources.');
                }, 0);
                return;
            }
            // Each `<source>` in turn fails; then the element waits.
            const sources = [];
            for (let c = apply(firstGet, el, []); c !== null; c = apply(nextGet, c, []))
                if (apply(typeGet, c, []) === 1 && apply(localGet, c, []) === 'source' && apply(nsGet, c, []) === HTML) sources.push(c);
            later(() => {
                if (generation !== s.generation) return;
                for (const source of sources) fire(source, 'error');
                s.networkState = 3;
                reject(s, 'NotSupportedError', 'The element has no supported sources.');
            }, 0);
        });
    }
    // The media element load algorithm (§4.8.11.5).
    function load(s) {
        s.generation++;
        reject(s, 'AbortError', 'The play() request was interrupted by a new load request.');
        if (s.networkState === 2 || s.networkState === 1) queue(s, 'abort');
        if (s.networkState !== 0) {
            queue(s, 'emptied');
            s.networkState = 0; s.readyState = 0;
            if (!s.paused) { s.paused = true; }
        }
        s.playbackRate = s.defaultPlaybackRate;
        s.error = null;
        select(s);
    }
    const errors = new WM(), ranges = new WM();
    function makeError(code, message) { const e = Object.create(MediaError.prototype); apply(wmSet, errors, [e, { code, message }]); return e; }
    const errorOf = o => { if (o === null || typeof o !== 'object' || !apply(wmHas, errors, [o])) throw new TE('Illegal invocation'); return apply(wmGet, errors, [o]); };
    function emptyRanges() { const r = Object.create(TimeRanges.prototype); apply(wmSet, ranges, [r, true]); return r; }
    const rangeOf = o => { if (o === null || typeof o !== 'object' || !apply(wmHas, ranges, [o])) throw new TE('Illegal invocation'); };
    const out = [];
    const M = 'HTMLMediaElement', V = 'HTMLVideoElement';
    const get = (i, name, f) => out.push([i, name, f, undefined, undefined, 0, true]);
    const both = (i, name, f, set) => out.push([i, name, f, set, undefined, 0, true]);
    const method = (i, name, length, f) => out.push([i, name, undefined, undefined, f, length, true]);
    get('MediaError', 'code', function () { return errorOf(this).code; });
    get('MediaError', 'message', function () { return errorOf(this).message; });
    get('TimeRanges', 'length', function () { rangeOf(this); return 0; });
    for (const name of ['start', 'end']) method('TimeRanges', name, 1, function (index) {
        rangeOf(this);
        if (arguments.length === 0) throw new TE("Failed to execute '" + name + "' on 'TimeRanges': 1 argument required, but only 0 present.");
        throw new DOMException("Failed to execute '" + name + "' on 'TimeRanges': The index provided (" + (index >>> 0) + ") is greater than or equal to the maximum bound (0).", 'IndexSizeError');
    });
    for (const [name, value] of [['MEDIA_ERR_ABORTED', 1], ['MEDIA_ERR_NETWORK', 2], ['MEDIA_ERR_DECODE', 3], ['MEDIA_ERR_SRC_NOT_SUPPORTED', 4]]) {
        Object.defineProperty(MediaError, name, { value, enumerable: true });
        Object.defineProperty(MediaError.prototype, name, { value, enumerable: true });
    }
    const mediaProto = HTMLMediaElement.prototype;
    for (const [name, value] of [['NETWORK_EMPTY', 0], ['NETWORK_IDLE', 1], ['NETWORK_LOADING', 2], ['NETWORK_NO_SOURCE', 3], ['HAVE_NOTHING', 0], ['HAVE_METADATA', 1],
        ['HAVE_CURRENT_DATA', 2], ['HAVE_FUTURE_DATA', 3], ['HAVE_ENOUGH_DATA', 4]]) {
        Object.defineProperty(HTMLMediaElement, name, { value, enumerable: true });
        Object.defineProperty(mediaProto, name, { value, enumerable: true });
    }
    get(M, 'error', function () { return media(this).error; });
    both(M, 'src', function () {
        media(this);
        const raw = apply(getAttribute, this, ['src']);
        if (raw === null) return '';
        const url = resolve(this, raw);
        return url === null ? raw : url;
    }, function (value) { const s = media(this); apply(setAttribute, this, ['src', String(value)]); load(s); });
    both(M, 'srcObject', function () { return media(this).srcObject; }, function (value) {
        const s = media(this);
        if (value !== null && typeof value !== 'object') throw new TE("Failed to set the 'srcObject' property on 'HTMLMediaElement': Failed to convert value to 'MediaStream'.");
        s.srcObject = value; load(s);
    });
    get(M, 'currentSrc', function () { return media(this).currentSrc; });
    both(M, 'crossOrigin', function () {
        media(this);
        const v = apply(getAttribute, this, ['crossorigin']);
        return v === null ? null : v.toLowerCase() === 'use-credentials' ? 'use-credentials' : 'anonymous';
    }, function (value) { media(this); if (value === null) apply(removeAttribute, this, ['crossorigin']); else apply(setAttribute, this, ['crossorigin', String(value)]); });
    get(M, 'networkState', function () { return media(this).networkState; });
    both(M, 'preload', function () {
        media(this);
        const v = apply(getAttribute, this, ['preload']);
        if (v === null) return 'metadata';
        const l = v.toLowerCase();
        return l === 'none' || l === 'metadata' ? l : l === 'auto' || l === '' ? 'auto' : 'metadata';
    }, function (value) { media(this); apply(setAttribute, this, ['preload', String(value)]); });
    for (const name of ['buffered', 'played', 'seekable']) get(M, name, function () { media(this); return emptyRanges(); });
    method(M, 'load', 0, function () { load(media(this)); });
    method(M, 'canPlayType', 1, function (type) {
        media(this);
        if (arguments.length === 0) throw new TE("Failed to execute 'canPlayType' on 'HTMLMediaElement': 1 argument required, but only 0 present.");
        String(type);
        return '';
    });
    get(M, 'readyState', function () { return media(this).readyState; });
    get(M, 'seeking', function () { media(this); return false; });
    both(M, 'currentTime', function () { return media(this).defaultTime; }, function (value) {
        const s = media(this);
        value = +value;
        if (!isFinite(value)) throw new TE("Failed to set the 'currentTime' property on 'HTMLMediaElement': The provided double value is non-finite.");
        s.defaultTime = value;
    });
    method(M, 'fastSeek', 1, function (time) { const s = media(this); time = +time; if (!isFinite(time)) throw new TE("Failed to execute 'fastSeek' on 'HTMLMediaElement': The provided double value is non-finite."); s.defaultTime = time; });
    get(M, 'duration', function () { media(this); return NaN; });
    get(M, 'paused', function () { return media(this).paused; });
    get(M, 'ended', function () { media(this); return false; });
    function rate(name) {
        both(M, name, function () { return media(this)[name]; }, function (value) {
            const s = media(this);
            value = +value;
            if (!isFinite(value)) throw new TE("Failed to set the '" + name + "' property on 'HTMLMediaElement': The provided double value is non-finite.");
            if (s[name] !== value) { s[name] = value; queue(s, 'ratechange'); }
        });
    }
    rate('defaultPlaybackRate'); rate('playbackRate');
    both(M, 'preservesPitch', function () { return media(this).preservesPitch; }, function (value) { media(this).preservesPitch = !!value; });
    function flag(i, name, attr) {
        both(i, name, function () { media(this, i === V); return apply(hasAttribute, this, [attr]); },
            function (value) { media(this, i === V); if (value) apply(setAttribute, this, [attr, '']); else apply(removeAttribute, this, [attr]); });
    }
    flag(M, 'autoplay', 'autoplay'); flag(M, 'loop', 'loop'); flag(M, 'controls', 'controls'); flag(M, 'defaultMuted', 'muted'); flag(V, 'playsInline', 'playsinline');
    flag(V, 'disablePictureInPicture', 'disablepictureinpicture'); flag(M, 'disableRemotePlayback', 'disableremoteplayback');
    method(M, 'play', 0, function () {
        let s;
        try { s = media(this); } catch (e) { return P.reject(e); }
        if (s.error !== null && errorOf(s.error).code === 4) return P.reject(new DOMException('The element has no supported sources.', 'NotSupportedError'));
        let entry;
        const promise = new P((resolve, reject) => { entry = { resolve, reject }; });
        s.pending.push(entry);
        if (s.networkState === 0 && !s.selecting) select(s);
        if (s.paused) { s.paused = false; queue(s, 'play'); queue(s, 'waiting'); }
        return promise;
    });
    method(M, 'pause', 0, function () {
        const s = media(this);
        if (s.networkState === 0 && !s.selecting) select(s);
        if (!s.paused) {
            s.paused = true;
            later(() => { fire(s.el, 'timeupdate'); fire(s.el, 'pause'); reject(s, 'AbortError', 'The play() request was interrupted by a call to pause().'); }, 0);
        }
    });
    both(M, 'volume', function () { return media(this).volume; }, function (value) {
        const s = media(this);
        value = +value;
        if (!isFinite(value)) throw new TE("Failed to set the 'volume' property on 'HTMLMediaElement': The provided double value is non-finite.");
        if (value < 0 || value > 1) throw new DOMException("Failed to set the 'volume' property on 'HTMLMediaElement': The volume provided (" + value + ") is outside the range [0, 1].", 'IndexSizeError');
        if (s.volume !== value) { s.volume = value; queue(s, 'volumechange'); }
    });
    both(M, 'muted', function () { return media(this).muted; }, function (value) {
        const s = media(this);
        value = !!value;
        if (s.muted !== value) { s.muted = value; queue(s, 'volumechange'); }
    });
    // Text tracks: the list (empty until `addTextTrack`) and plain tracks.
    const lists = new WM(), tracks = new WM();
    function trackList(s) {
        if (s.tracks !== null) return s.tracks;
        let list;
        list = Object.setPrototypeOf(new EventTarget(), TextTrackList.prototype);
        apply(wmSet, lists, [list, []]);
        s.tracks = list;
        return list;
    }
    const listOf = o => { if (o === null || typeof o !== 'object' || !apply(wmHas, lists, [o])) throw new TE('Illegal invocation'); return apply(wmGet, lists, [o]); };
    const trackOf = o => { if (o === null || typeof o !== 'object' || !apply(wmHas, tracks, [o])) throw new TE('Illegal invocation'); return apply(wmGet, tracks, [o]); };
    get(M, 'textTracks', function () { return trackList(media(this)); });
    get('TextTrackList', 'length', function () { return listOf(this).length; });
    method('TextTrackList', 'getTrackById', 1, function (id) { const all = listOf(this); id = String(id); for (const t of all) if (trackOf(t).id === id) return t; return null; });
    method('TextTrackList', 'item', 1, function (index) { const t = listOf(this)[index >>> 0]; return t === undefined ? null : t; });
    Object.defineProperty(TextTrackList.prototype, Symbol.iterator, { value: function values() { return listOf(this).slice()[Symbol.iterator](); }, writable: true, configurable: true });
    method(M, 'addTextTrack', 1, function (kind, label, language) {
        const s = media(this);
        if (arguments.length === 0) throw new TE("Failed to execute 'addTextTrack' on 'HTMLMediaElement': 1 argument required, but only 0 present.");
        kind = String(kind);
        if (kind !== 'subtitles' && kind !== 'captions' && kind !== 'descriptions' && kind !== 'chapters' && kind !== 'metadata')
            throw new TE("Failed to execute 'addTextTrack' on 'HTMLMediaElement': The provided value '" + kind + "' is not a valid enum value of type TextTrackKind.");
        let track;
        track = Object.setPrototypeOf(new EventTarget(), TextTrack.prototype);
        apply(wmSet, tracks, [track, { kind, label: label === undefined ? '' : String(label), language: language === undefined ? '' : String(language), id: '', mode: 'hidden', cues: [] }]);
        const list = trackList(s);
        const all = listOf(list);
        // The list's indexed property for the new track.
        Object.defineProperty(list, all.length, { value: track, enumerable: true, configurable: true });
        all.push(track);
        later(() => { try { const e = new Ev('addtrack'); apply(dispatch, list, [e]); } catch (e) {} }, 0);
        return track;
    });
    for (const name of ['kind', 'label', 'language', 'id']) get('TextTrack', name, function () { return trackOf(this)[name]; });
    both('TextTrack', 'mode', function () { return trackOf(this).mode; }, function (value) {
        const t = trackOf(this);
        value = String(value);
        if (value === 'disabled' || value === 'hidden' || value === 'showing') t.mode = value;
    });
    get('TextTrack', 'cues', function () { const t = trackOf(this); return t.mode === 'disabled' ? null : t.cues.slice(); });
    get('TextTrack', 'activeCues', function () { const t = trackOf(this); return t.mode === 'disabled' ? null : []; });
    method('TextTrack', 'addCue', 1, function (cue) { const t = trackOf(this); if (t.cues.indexOf(cue) < 0) t.cues.push(cue); });
    method('TextTrack', 'removeCue', 1, function (cue) {
        const t = trackOf(this), at = t.cues.indexOf(cue);
        if (at < 0) throw new DOMException("Failed to execute 'removeCue' on 'TextTrack': The specified cue is not listed in the TextTrack's list of cues.", 'NotFoundError');
        t.cues.splice(at, 1);
    });
    // HTMLVideoElement.
    function size(name) {
        both(V, name, function () {
            media(this, true);
            const v = apply(getAttribute, this, [name]);
            const n = v === null ? NaN : parseInt(v, 10);
            return n >= 0 && n <= 2147483647 ? n : 0;
        }, function (value) { media(this, true); value >>>= 0; apply(setAttribute, this, [name, String(value > 2147483647 ? 0 : value)]); });
    }
    size('width'); size('height');
    get(V, 'videoWidth', function () { media(this, true); return 0; });
    get(V, 'videoHeight', function () { media(this, true); return 0; });
    both(V, 'poster', function () {
        media(this, true);
        const raw = apply(getAttribute, this, ['poster']);
        if (raw === null) return '';
        const url = resolve(this, raw);
        return url === null ? raw : url;
    }, function (value) { media(this, true); apply(setAttribute, this, ['poster', String(value)]); });
    method(V, 'getVideoPlaybackQuality', 0, function () {
        media(this, true);
        return { creationTime: performance.now(), droppedVideoFrames: 0, totalVideoFrames: 0, corruptedVideoFrames: 0 };
    });
    return out;
})"#;

/// Register the interfaces and members; after the element interfaces
/// and `DOMException`.
pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    let target = crate::members::interface_pair("EventTarget", context)?;
    for name in ["MediaError", "TimeRanges"] {
        if crate::members::interface_pair(name, context)?.is_none() {
            crate::window::interface(name, None, context)?;
        }
    }
    for name in ["TextTrackList", "TextTrack"] {
        if crate::members::interface_pair(name, context)?.is_none() {
            crate::window::interface(name, target.clone(), context)?;
        }
    }
    let given = [context.global_object().get(js_string!("DOMException"), context)?];
    let factory = context.eval(Source::from_bytes(SOURCE.as_bytes()))?;
    let Some(entries) = factory.as_object().map(|f| f.call(&JsValue::undefined(), &given, context)).transpose()?.and_then(|v| v.as_object()) else {
        return Ok(());
    };
    crate::members::install(&entries, context)
}
