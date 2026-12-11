//! `HTMLMediaElement`, `HTMLVideoElement`, `MediaError`, `TimeRanges`,
//! `TextTrackList` (HTML §4.8.11): the element's states, members and
//! events; the load, resource selection and resource fetch algorithms
//! (`src`, the `<source>` children in turn, `preload`); playing, seeking
//! and the ready state from what is buffered. What is played is a
//! MediaSource (`mse`) or a file given by URL (`mediafile`), reached
//! through the bridge object alike.
//!
//! The state of an element is made when one of these members is first
//! touched: by a script, or by the host for an element the tree noted
//! (made with a `src`, its `src` set, a `<source>` put into it), so an
//! element no script looks at loads and plays as one that is.

use boa_engine::{Context, JsResult, JsValue, Source, js_string};

const SOURCE: &str = r#"(function (DOMException, bridge) {
    'use strict';
    const TE = TypeError, apply = Reflect.apply, WM = WeakMap;
    const now = performance.now.bind(performance), clear = clearTimeout;
    // Two times this close are the same time; this much buffered ahead
    // is "enough data".
    const EPS = 1e-6, ENOUGH = 3;
    const wmGet = WM.prototype.get, wmSet = WM.prototype.set, wmHas = WM.prototype.has;
    const desc = (proto, name) => Object.getOwnPropertyDescriptor(proto, name);
    const E = Element.prototype, N = Node.prototype;
    const getAttribute = E.getAttribute, setAttribute = E.setAttribute, hasAttribute = E.hasAttribute, removeAttribute = E.removeAttribute;
    const localGet = desc(E, 'localName').get, nsGet = desc(E, 'namespaceURI').get, baseGet = desc(N, 'baseURI').get;
    const firstGet = desc(N, 'firstChild').get, nextGet = desc(N, 'nextSibling').get, typeGet = desc(N, 'nodeType').get;
    const dispatch = EventTarget.prototype.dispatchEvent, Ev = Event, later = setTimeout, P = Promise, U = URL;
    const HTML = 'http://www.w3.org/1999/xhtml';
    // The element's own watch on its child list (the pointer of the
    // resource selection algorithm follows what is inserted and removed).
    const MO = MutationObserver, moObserve = MO.prototype.observe, moDisconnect = MO.prototype.disconnect, moTake = MO.prototype.takeRecords;
    const MR = MutationRecord.prototype;
    const recAdded = desc(MR, 'addedNodes').get, recRemoved = desc(MR, 'removedNodes').get, recPrev = desc(MR, 'previousSibling').get, recNext = desc(MR, 'nextSibling').get;
    const matchQuery = typeof matchMedia === 'function' ? matchMedia : null, global = globalThis;
    const states = new WM();
    function media(el, video) {
        let local;
        try { local = apply(localGet, el, []); } catch (e) { throw new TE('Illegal invocation'); }
        if (apply(nsGet, el, []) !== HTML || (local !== 'video' && (video || local !== 'audio'))) throw new TE('Illegal invocation');
        if (apply(wmHas, states, [el])) {
            const s = apply(wmGet, states, [el]);
            // What the tree noted since the element was last looked at:
            // its `src` was set (the load algorithm), a `<source>` was
            // put into it (its insertion steps).
            const note = bridge === undefined ? 0 : bridge.note(el);
            if (note & 1) load(s);
            else if ((note & 2) && s.networkState === 0 && !s.selecting && !apply(hasAttribute, el, ['src'])) select(s);
            // `preload` or `autoplay` changed: more may be wanted now.
            if (note & 8) { kick(s); netTick(s); }
            // Its `poster` or `controls` changed, or it came into the page.
            if (note & 20) tellLook(s);
            return s;
        }
        const s = {
            el, error: null, networkState: 0, readyState: 0, paused: true, pending: [], currentSrc: '', srcObject: null, volume: 1, muted: apply(hasAttribute, el, ['muted']),
            defaultPlaybackRate: 1, playbackRate: 1, preservesPitch: true, defaultTime: 0, generation: 0, tracks: null, selecting: false,
            // With a source attached (a MediaSource, or a file): the
            // source, the playback position, and the clock that moves it
            // while playing.
            ms: null, position: 0, running: false, anchorPos: 0, anchorAt: 0, limit: 0, tick: 0, seeking: false, endedFired: false, loadedData: false,
            width: 0, height: 0, played: [], autoplaying: true,
            // The show poster flag and the delaying-the-load-event flag.
            showPoster: true, delaying: false, atEnd: false,
            // Resource selection over `<source>` children: the pointer
            // (the nodes before and after it), the watch on the child
            // list, whether it waits for a new child; what a candidate
            // that cannot be used leads to.
            pointer: null, observer: null, waiting: false, sourceFailed: null,
            // The fetch: the timer of its events, whether `stalled` was
            // fired for this silence, the start put off by
            // `preload=none`, and whether playback was asked for (all of
            // the file is wanted from then on).
            netTimer: 0, stalled: false, deferred: null, wantAll: false,
            // What the tab draws: a video's poster (its resolved URL as
            // last told), and the controls (told, and what the tab's
            // drawing of them reads and does).
            video: local === 'video', posterUrl: null, controls: false, panel: null,
        };
        s.panel = makePanel(s);
        apply(wmSet, states, [el, s]);
        // What the tree noted is what is looked at now.
        if (bridge !== undefined) bridge.note(el);
        tellLook(s);
        // What the element has: its `src` or `<source>` children start
        // the selection, as when it was made.
        if (apply(hasAttribute, el, ['src']) || hasSource(el)) select(s);
        return s;
    }
    const isSource = c => apply(typeGet, c, []) === 1 && apply(localGet, c, []) === 'source' && apply(nsGet, c, []) === HTML;
    function hasSource(el) {
        for (let c = apply(firstGet, el, []); c !== null; c = apply(nextGet, c, [])) if (isSource(c)) return true;
        return false;
    }
    // For the host: look at an element the tree noted.
    if (bridge !== undefined) bridge.touch = el => { media(el); };
    // The tab hears what it draws of the element: the poster's URL (a
    // video's `poster`, resolved; none for an empty one) and whether the
    // element has `controls`.
    function tellLook(s) {
        if (bridge === undefined) return;
        const el = s.el;
        if (s.video) {
            const raw = apply(getAttribute, el, ['poster']);
            const url = raw === null || raw === '' ? null : resolve(el, raw);
            if (url !== s.posterUrl) { s.posterUrl = url; bridge.posterUrl(el, url); }
        }
        const controls = apply(hasAttribute, el, ['controls']);
        if (controls !== s.controls) { s.controls = controls; bridge.controls(el, controls ? s.panel : null); }
    }
    // The controls the tab draws: `state` is what they show (it reads no
    // tree: the tab asks while it paints), `act` what the user did with
    // them (a task of its own).
    function makePanel(s) {
        return {
            state() {
                const on = playing(s);
                const out = [s.paused ? 1 : 0, on && isEnded(s) ? 1 : 0, on ? position(s) : s.defaultTime, on ? bridge.duration(s.ms) : NaN, s.volume, s.muted ? 1 : 0,
                    s.video ? 1 : 0, s.readyState, s.seeking || (!s.paused && s.readyState < 3 && s.error === null) ? 1 : 0, s.error !== null ? 1 : 0];
                if (s.ms !== null) for (const r of bridge.buffered(s.ms)) out.push(r[0], r[1]);
                return out;
            },
            act(kind, value) {
                if (kind === 0) {
                    if (s.paused || isEnded(s)) { const p = apply(playMethod, s.el, []); if (p !== undefined) apply(P.prototype.catch, p, [() => {}]); }
                    else apply(pauseMethod, s.el, []);
                } else if (kind === 1) {
                    if (playing(s)) seek(s, value); else s.defaultTime = Math.max(value, 0);
                } else if (kind === 2) {
                    value = Math.min(Math.max(value, 0), 1);
                    // Moving the slider is heard: it unmutes.
                    if (value > 0) setMuted(s, false);
                    setVolume(s, value);
                } else if (kind === 3) setMuted(s, !s.muted);
            },
        };
    }
    let playMethod, pauseMethod;
    function setVolume(s, value) {
        if (s.volume !== value) { s.volume = value; queue(s, 'volumechange'); if (s.ms !== null) bridge.volume(s.ms, s.muted ? 0 : value); }
    }
    function setMuted(s, value) {
        if (s.muted !== value) { s.muted = value; queue(s, 'volumechange'); if (s.ms !== null) bridge.volume(s.ms, value ? 0 : s.volume); }
    }
    function setPoster(s, show) {
        if (s.showPoster === show) return;
        s.showPoster = show;
        if (bridge !== undefined) bridge.poster(s.el, show);
    }
    function setDelaying(s, delaying) {
        if (s.delaying === delaying) return;
        s.delaying = delaying;
        if (bridge !== undefined) bridge.delaying(delaying ? 1 : -1);
    }
    // How much of a file the element wants loaded now: nothing (0), the
    // metadata and the frame at the position (1), all of it (2).
    function appetite(s) {
        if (s.wantAll || !s.paused || apply(hasAttribute, s.el, ['autoplay'])) return 2;
        const v = apply(getAttribute, s.el, ['preload']);
        if (v === null) return 1;
        const l = v.toLowerCase();
        return l === 'none' ? 0 : l === 'auto' || l === '' ? 2 : 1;
    }
    // A fetch `preload=none` put off starts when something wants data.
    function kick(s) {
        if (s.deferred === null || appetite(s) === 0) return;
        const start = s.deferred; s.deferred = null;
        start();
    }
    const fire = (target, name) => { try { apply(dispatch, target, [new Ev(name)]); } catch (e) { later(() => { throw e; }, 0); } };
    const queue = (s, name, generation) => later(() => { if (generation === undefined || generation === s.generation) fire(s.el, name); }, 0);
    function resolve(el, raw) { try { return new U(raw, apply(baseGet, el, [])).href; } catch (e) { return null; } }
    function reject(s, name, message) {
        const pending = s.pending; s.pending = [];
        for (const p of pending) p.reject(new DOMException(message, name));
    }
    // The source the element plays from is let go, and what served it.
    function dropSource(s) {
        if (s.netTimer !== 0) { clear(s.netTimer); s.netTimer = 0; }
        s.sourceFailed = null; s.deferred = null; s.stalled = false;
        if (s.ms !== null) { const m = s.ms; s.ms = null; bridge.detach(m); }
    }
    function stopWatching(s) {
        if (s.observer !== null) { apply(moDisconnect, s.observer, []); s.observer = null; }
        s.pointer = null; s.waiting = false;
    }
    // The pointer of the resource selection algorithm, kept through the
    // changes of the child list: a node inserted where the pointer is
    // comes after it; when the node before or after it is removed, the
    // one that was beyond takes its place.
    function applyRecords(s, records) {
        const p = s.pointer;
        if (p === null) return;
        for (const r of records) {
            const prev = apply(recPrev, r, []), next = apply(recNext, r, []), added = apply(recAdded, r, []), removed = apply(recRemoved, r, []);
            for (let i = 0; i < removed.length; i++) {
                const n = removed[i];
                if (n === p.prev) p.prev = prev; else if (n === p.next) p.next = next;
            }
            if (added.length > 0 && prev === p.prev && next === p.next) p.next = added[0];
        }
    }
    function watchChildren(s, generation) {
        const observer = new MO(records => {
            if (generation !== s.generation || s.observer !== observer) return;
            applyRecords(s, records);
            // Waiting for a new child: there is one after the pointer.
            if (s.waiting && s.pointer !== null && s.pointer.next !== null) {
                s.waiting = false;
                P.resolve().then(() => {
                    if (generation !== s.generation) return;
                    setDelaying(s, true);
                    s.networkState = 2;
                    nextCandidate(s, generation);
                });
            }
        });
        apply(moObserve, observer, [s.el, { childList: true }]);
        s.observer = observer;
    }
    // "Failed with attribute": the dedicated media source failure steps.
    function dedicatedFailure(s, generation, message) {
        later(() => {
            if (generation !== s.generation) return;
            dropSource(s);
            s.error = makeError(4, message);
            s.networkState = 3;
            setPoster(s, true);
            fire(s.el, 'error');
            reject(s, 'NotSupportedError', 'The element has no supported sources.');
            setDelaying(s, false);
        }, 0);
    }
    // "Failed with elements": `error` at the candidate, then the next.
    function failedWithElements(s, candidate, generation) {
        dropSource(s);
        later(() => { if (generation === s.generation) fire(candidate, 'error'); }, 0);
        P.resolve().then(() => { if (generation === s.generation) nextCandidate(s, generation); });
    }
    // "Find next candidate": the next `<source>` after the pointer, or
    // "waiting" at the end of the list.
    function nextCandidate(s, generation) {
        const p = s.pointer;
        if (p === null) return;
        if (s.observer !== null) applyRecords(s, apply(moTake, s.observer, []));
        for (;;) {
            const node = p.next;
            if (node === null) {
                s.networkState = 3;
                setPoster(s, true);
                setDelaying(s, false);
                s.waiting = true;
                reject(s, 'NotSupportedError', 'The element has no supported sources.');
                return;
            }
            p.prev = node; p.next = apply(nextGet, node, []);
            if (isSource(node)) { processCandidate(s, node, generation); return; }
        }
    }
    // "Process candidate": a `<source>` with no usable `src`, a `type`
    // the engine cannot play or a `media` that does not match is passed.
    function processCandidate(s, candidate, generation) {
        const fail = () => failedWithElements(s, candidate, generation);
        const src = apply(getAttribute, candidate, ['src']);
        if (src === null || src === '') { fail(); return; }
        const url = resolve(candidate, src);
        if (url === null) { fail(); return; }
        const type = apply(getAttribute, candidate, ['type']);
        if (type !== null && /^\s*[^\s\/;]+\/[^\s\/;]+/.test(type) && !bridge.supported(type)) { fail(); return; }
        const query = apply(getAttribute, candidate, ['media']);
        if (query !== null && matchQuery !== null) {
            let matches = true;
            try { matches = apply(matchQuery, global, [query]).matches; } catch (e) {}
            if (!matches) { fail(); return; }
        }
        s.currentSrc = url;
        fetchResource(s, url, generation, fail);
    }
    const corsOf = el => { const v = apply(getAttribute, el, ['crossorigin']); return v === null ? 0 : v.toLowerCase() === 'use-credentials' ? 2 : 1; };
    // The resource fetch algorithm (§4.8.11.5): a MediaSource's object
    // URL attaches the source; a blob's gives its bytes; any other URL
    // is fetched. `fail` runs when the resource turns out not to be
    // usable (before its metadata is known).
    function fetchResource(s, url, generation, fail) {
        const el = s.el;
        const source = bridge.lookup(url);
        const start = () => {
            const host = hostOf(s);
            let m = source;
            if (m !== null) {
                if (!bridge.attach(m, host, el)) m = null;
            } else {
                const blob = bridge.blob(url);
                m = blob !== null ? bridge.openBlob(blob, host, el) : /^blob:/i.test(url) ? null : bridge.open(url, corsOf(el), host, el);
            }
            if (m === null) { fail(); return; }
            s.ms = m;
            s.sourceFailed = fail;
            bridge.rate(m, s.playbackRate);
            bridge.volume(m, s.muted ? 0 : s.volume);
            if (m.file !== undefined) netTick(s);
        };
        // `preload=none`: nothing is fetched until something asks.
        if (source === null && appetite(s) === 0) {
            s.networkState = 1;
            queue(s, 'suspend', generation);
            later(() => { if (generation === s.generation && s.deferred !== null) setDelaying(s, false); }, 0);
            s.deferred =() => { if (generation !== s.generation) return; setDelaying(s, true); s.networkState = 2; start(); };
            return;
        }
        start();
    }
    // The fetch of a file: the reader is told where playback is and how
    // much is wanted, and what it says of the fetch becomes the network
    // state and its events (`progress` while bytes come, `stalled` when
    // none has for three seconds, `suspend` when the fetch rests).
    function netState(s, flags) {
        const generation = s.generation;
        if (flags & 8) return;
        if (flags & 2) {
            s.networkState = 2;
            if (flags & 1) { s.stalled = false; queue(s, 'progress', generation); }
            else if (!s.stalled && bridge.quiet(s.ms) > 3000) { s.stalled = true; queue(s, 'stalled', generation); }
            if (s.netTimer === 0) s.netTimer = later(() => { s.netTimer = 0; if (generation === s.generation) netTick(s); }, 350);
        } else if (s.networkState === 2) {
            if (flags & 1) queue(s, 'progress', generation);
            s.networkState = 1; s.stalled = false;
            queue(s, 'suspend', generation);
            later(() => { if (generation === s.generation) setDelaying(s, false); }, 0);
        }
    }
    function netTick(s) {
        const f = s.ms;
        if (f === null || f.file === undefined) return;
        netState(s, bridge.drive(f, position(s), appetite(s), s.readyState < 4 || s.seeking));
    }
    // The resource selection algorithm (§4.8.11.5).
    function select(s) {
        s.networkState = 3;
        setPoster(s, true);
        setDelaying(s, true);
        s.selecting = true;
        const generation = s.generation;
        P.resolve().then(() => {
            if (generation !== s.generation) return;
            s.selecting = false;
            const el = s.el;
            const src = apply(getAttribute, el, ['src']);
            let first = null;
            if (s.srcObject === null && src === null) {
                for (let c = apply(firstGet, el, []); c !== null; c = apply(nextGet, c, [])) if (isSource(c)) { first = c; break; }
                if (first === null) { s.networkState = 0; setDelaying(s, false); return; }
            }
            s.networkState = 2;
            queue(s, 'loadstart', generation);
            if (s.srcObject !== null) { dedicatedFailure(s, generation, 'MEDIA_ELEMENT_ERROR: Format error'); return; }
            if (src !== null) {
                if (src === '') { dedicatedFailure(s, generation, 'MEDIA_ELEMENT_ERROR: Empty src attribute'); return; }
                const url = resolve(el, src);
                if (url === null) { dedicatedFailure(s, generation, 'MEDIA_ELEMENT_ERROR: Format error'); return; }
                s.currentSrc = url;
                fetchResource(s, url, generation, () => dedicatedFailure(s, generation, 'MEDIA_ELEMENT_ERROR: Format error'));
                return;
            }
            // The `<source>` children in turn, from the first.
            s.pointer = { prev: first, next: apply(nextGet, first, []) };
            watchChildren(s, generation);
            processCandidate(s, first, generation);
        });
    }
    // The media element load algorithm (§4.8.11.5).
    function load(s) {
        stop(s);
        s.generation++;
        stopWatching(s);
        reject(s, 'AbortError', 'The play() request was interrupted by a new load request.');
        if (s.networkState === 2 || s.networkState === 1) queue(s, 'abort');
        if (s.networkState !== 0) {
            queue(s, 'emptied');
            s.networkState = 0; s.readyState = 0;
            if (!s.paused) { s.paused = true; }
        }
        // The source the element played from is detached (after
        // `emptied` is queued, as the load algorithm orders them).
        dropSource(s);
        s.position = 0; s.seeking = false; s.endedFired = false; s.loadedData = false; s.width = 0; s.height = 0; s.played = []; s.autoplaying = true;
        s.wantAll = false;
        s.playbackRate = s.defaultPlaybackRate;
        s.error = null;
        select(s);
    }
    // ----- playing from a MediaSource -----

    // The current playback position: where the clock has it while it
    // runs, never past the end of the buffered range it runs in.
    function position(s) {
        if (!s.running || s.ms === null) return s.position;
        // The player's clock (the sound the device has played, or the
        // wall clock when there is none) is the position.
        return Math.min(Math.max(bridge.time(s.ms), s.anchorPos), s.limit);
    }
    function addPlayed(s, from, to) {
        if (!(to > from)) return;
        const all = s.played.concat([[from, to]]).sort((a, b) => a[0] - b[0]);
        const merged = [];
        for (const r of all) {
            const last = merged[merged.length - 1];
            if (last !== undefined && r[0] <= last[1]) last[1] = Math.max(last[1], r[1]); else merged.push([r[0], r[1]]);
        }
        s.played = merged;
    }
    function stop(s) {
        if (!s.running) return;
        s.position = position(s);
        addPlayed(s, s.anchorPos, s.position);
        s.running = false;
        if (s.ms !== null) bridge.pause(s.ms);
        if (s.tick !== 0) { clear(s.tick); s.tick = 0; }
    }
    function start(s, limit) {
        s.anchorPos = s.position; s.anchorAt = now(); s.limit = limit; s.running = true;
        bridge.play(s.ms, s.position);
        const generation = s.generation;
        const tick = () => {
            s.tick = 0;
            if (!s.running || generation !== s.generation) return;
            monitor(s);
            if (s.running) { fire(s.el, 'timeupdate'); s.tick = later(tick, 250); }
        };
        s.tick = later(tick, 250);
    }
    function resolvePlay(s) {
        const pending = s.pending; s.pending = [];
        for (const p of pending) p.resolve(undefined);
    }
    function notifyPlaying(s) {
        const generation = s.generation;
        later(() => { if (generation !== s.generation) return; fire(s.el, 'playing'); resolvePlay(s); }, 0);
    }
    // The ready state changed (HTML §4.8.11.7).
    function setReady(s, next) {
        const prev = s.readyState;
        if (prev === next) return;
        s.readyState = next;
        const generation = s.generation;
        // The load event is held back until `loadeddata` has been fired.
        if (prev <= 1 && next >= 2 && !s.loadedData) {
            s.loadedData = true;
            later(() => { if (generation !== s.generation) return; fire(s.el, 'loadeddata'); setDelaying(s, false); }, 0);
        }
        if (prev >= 3 && next <= 2) {
            // Nothing waits at the end of the media: playback ends there
            // (or, looping, goes back to the start).
            if (!s.paused && !s.endedFired && !s.atEnd) { queue(s, 'timeupdate', generation); queue(s, 'waiting', generation); }
            return;
        }
        if (prev <= 2 && next >= 3) {
            queue(s, 'canplay', generation);
            if (!s.paused) notifyPlaying(s);
        }
        if (next === 4) {
            // `canplaythrough`, then what autoplay starts (§4.8.11.7).
            queue(s, 'canplaythrough', generation);
            if (s.paused && apply(hasAttribute, s.el, ['autoplay']) && s.autoplaying) {
                s.paused = false;
                setPoster(s, false);
                queue(s, 'play', generation);
                notifyPlaying(s);
            }
        }
    }
    // The position reached the end of the media (§4.8.11.8).
    function reachEnd(s, duration) {
        if (s.endedFired) return;
        stop(s);
        s.position = duration;
        if (apply(hasAttribute, s.el, ['loop'])) { seek(s, 0); return; }
        s.endedFired = true;
        const generation = s.generation;
        later(() => {
            if (generation !== s.generation) return;
            fire(s.el, 'timeupdate');
            if (!s.paused) {
                s.paused = true;
                fire(s.el, 'pause');
                reject(s, 'AbortError', 'The play() request was interrupted because the media ended.');
            }
            fire(s.el, 'ended');
        }, 0);
    }
    // The ready state from what is buffered at the playback position
    // (Media Source Extensions §3.15.5), a seek that was waiting for
    // data, the end of the media, and whether the clock runs.
    function monitor(s) {
        look(s);
        // A file's reader hears where playback is now and whether the
        // element waits for data.
        if (s.ms !== null && s.ms.file !== undefined && s.readyState !== 0) netTick(s);
    }
    function look(s) {
        const m = s.ms;
        if (m === null || s.readyState === 0) return;
        const t = position(s), duration = bridge.duration(m), ended = bridge.ended(m);
        const ranges = bridge.buffered(m);
        let range = null;
        for (const r of ranges) if (r[0] - EPS <= t && t < r[1] - EPS) { range = r; break; }
        if (range === null) for (const r of ranges) if (r[0] - EPS <= t && t <= r[1] + EPS) { range = r; break; }
        const atEnd = ended && duration === duration && t >= duration - EPS;
        let next = 1;
        if (range !== null) {
            const ahead = range[1] - t;
            next = ahead <= EPS ? 2 : ahead >= ENOUGH || (ended && range[1] >= duration - EPS) ? 4 : 3;
        }
        if (s.running) s.limit = range !== null ? range[1] : t;
        s.atEnd = atEnd;
        setReady(s, next);
        if (s.seeking && next >= 2) {
            s.seeking = false;
            queue(s, 'timeupdate', s.generation); queue(s, 'seeked', s.generation);
        }
        if (atEnd && !s.seeking) { reachEnd(s, duration); return; }
        const want = !s.paused && !s.seeking && next >= 3;
        if (want && !s.running) start(s, range[1]); else if (!want && s.running) stop(s);
    }
    // The seek algorithm (§4.8.11.9) over a MediaSource: the position
    // moves at once; `seeked` waits for data there.
    function seek(s, time) {
        if (s.ms === null || s.readyState === 0) return;
        setPoster(s, false);
        stop(s);
        const duration = bridge.duration(s.ms);
        if (duration === duration) time = Math.min(time, duration);
        s.position = Math.max(time, 0);
        s.seeking = true; s.endedFired = false;
        bridge.seek(s.ms, s.position);
        queue(s, 'seeking', s.generation);
        monitor(s);
    }
    const playing = s => s.ms !== null && s.readyState > 0;
    const isEnded = s => playing(s) && bridge.ended(s.ms) && position(s) >= bridge.duration(s.ms) - EPS;
    // What a MediaSource calls on the element it is attached to.
    function hostOf(s) {
        const generation = s.generation + 0;
        const live = () => generation === s.generation && s.ms !== null;
        return {
            // Every source buffer has its initialization segment.
            metadata() {
                if (!live() || s.readyState !== 0) return;
                // The resource is one the element plays: the selection
                // is over.
                s.sourceFailed = null;
                stopWatching(s);
                const size = bridge.size(s.ms);
                s.width = size[0]; s.height = size[1];
                bridge.sized(s.ms, s.width, s.height);
                s.readyState = 1;
                if (s.ms.file !== undefined) {
                    // A file: its duration and size are known with its
                    // metadata, in the order the fetch algorithm sets
                    // them.
                    queue(s, 'durationchange', generation);
                    if (s.width > 0) queue(s, 'resize', generation);
                    queue(s, 'loadedmetadata', generation);
                } else {
                    queue(s, 'loadedmetadata', generation);
                    if (s.width > 0) queue(s, 'resize', generation);
                }
                if (s.defaultTime > 0) { const t = s.defaultTime; s.defaultTime = 0; seek(s, t); } else monitor(s);
            },
            resized() {
                if (!live() || s.readyState === 0) return;
                const size = bridge.size(s.ms);
                if (size[0] === s.width && size[1] === s.height) return;
                s.width = size[0]; s.height = size[1];
                bridge.sized(s.ms, s.width, s.height);
                queue(s, 'resize', generation);
            },
            monitor() { if (live()) monitor(s); },
            durationChanged() {
                if (!live()) return;
                queue(s, 'durationchange', generation);
                if (s.readyState > 0 && position(s) > bridge.duration(s.ms)) seek(s, bridge.duration(s.ms));
            },
            // `endOfStream('network' | 'decode')`, or an append error.
            fail(code) {
                if (!live()) return;
                stop(s);
                if (s.readyState === 0 && s.sourceFailed !== null && s.ms.file !== undefined) {
                    // The resource cannot be used: the selection goes on
                    // (the next `<source>`, or the failure of `src`).
                    const failed = s.sourceFailed; s.sourceFailed = null;
                    failed();
                    return;
                }
                if (s.netTimer !== 0) { clear(s.netTimer); s.netTimer = 0; }
                setDelaying(s, false);
                if (s.readyState === 0) {
                    s.error = makeError(4, 'MEDIA_ELEMENT_ERROR: Format error');
                    s.networkState = 3;
                    later(() => { if (generation !== s.generation) return; fire(s.el, 'error'); reject(s, 'NotSupportedError', 'The element has no supported sources.'); }, 0);
                } else {
                    s.error = makeError(code, code === 2 ? 'MEDIA_ELEMENT_ERROR: Network error' : 'PIPELINE_ERROR_DECODE');
                    s.networkState = 1;
                    queue(s, 'error', generation);
                }
            },
            time() { return position(s); },
            errored() { return s.error !== null; },
        };
    }

    const errors = new WM(), ranges = new WM();
    function makeError(code, message) { const e = Object.create(MediaError.prototype); apply(wmSet, errors, [e, { code, message }]); return e; }
    const errorOf = o => { if (o === null || typeof o !== 'object' || !apply(wmHas, errors, [o])) throw new TE('Illegal invocation'); return apply(wmGet, errors, [o]); };
    function makeRanges(list) { const r = Object.create(TimeRanges.prototype); apply(wmSet, ranges, [r, list]); return r; }
    const rangeOf = o => { if (o === null || typeof o !== 'object' || !apply(wmHas, ranges, [o])) throw new TE('Illegal invocation'); return apply(wmGet, ranges, [o]); };
    if (bridge !== undefined) bridge.ranges = makeRanges;
    const out = [];
    const M = 'HTMLMediaElement', V = 'HTMLVideoElement';
    const get = (i, name, f) => out.push([i, name, f, undefined, undefined, 0, true]);
    const both = (i, name, f, set) => out.push([i, name, f, set, undefined, 0, true]);
    const method = (i, name, length, f) => out.push([i, name, undefined, undefined, f, length, true]);
    get('MediaError', 'code', function () { return errorOf(this).code; });
    get('MediaError', 'message', function () { return errorOf(this).message; });
    get('TimeRanges', 'length', function () { return rangeOf(this).length; });
    for (const [name, at] of [['start', 0], ['end', 1]]) method('TimeRanges', name, 1, function (index) {
        const list = rangeOf(this);
        if (arguments.length === 0) throw new TE("Failed to execute '" + name + "' on 'TimeRanges': 1 argument required, but only 0 present.");
        index >>>= 0;
        if (index >= list.length) throw new DOMException("Failed to execute '" + name + "' on 'TimeRanges': The index provided (" + index + ") is greater than or equal to the maximum bound (" + list.length + ").", 'IndexSizeError');
        return list[index][at];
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
    }, function (value) {
        // Setting the attribute is what loads (the tree notes it, and
        // the element hears of it when looked at).
        media(this); apply(setAttribute, this, ['src', String(value)]); media(this);
    });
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
    }, function (value) { media(this); apply(setAttribute, this, ['preload', String(value)]); media(this); });
    get(M, 'buffered', function () { const s = media(this); return makeRanges(s.ms === null ? [] : bridge.buffered(s.ms)); });
    get(M, 'played', function () {
        const s = media(this);
        if (!playing(s)) return makeRanges([]);
        const list = s.played.map(r => [r[0], r[1]]);
        if (s.running) { const t = position(s); if (t > s.anchorPos) list.push([s.anchorPos, t]); }
        return makeRanges(list);
    });
    // Media Source Extensions §3.15.2: the seekable ranges of a source.
    get(M, 'seekable', function () {
        const s = media(this);
        if (!playing(s)) return makeRanges([]);
        const duration = bridge.duration(s.ms);
        if (duration !== duration) return makeRanges([]);
        if (duration !== Infinity) return makeRanges([[0, duration]]);
        const buffered = bridge.buffered(s.ms), live = bridge.live(s.ms);
        if (live !== null) {
            if (buffered.length === 0) return makeRanges([[live[0], live[1]]]);
            return makeRanges([[Math.min(live[0], buffered[0][0]), Math.max(live[1], buffered[buffered.length - 1][1])]]);
        }
        return makeRanges(buffered.length === 0 ? [] : [[0, buffered[buffered.length - 1][1]]]);
    });
    method(M, 'load', 0, function () { load(media(this)); });
    method(M, 'canPlayType', 1, function (type) {
        media(this);
        if (arguments.length === 0) throw new TE("Failed to execute 'canPlayType' on 'HTMLMediaElement': 1 argument required, but only 0 present.");
        type = String(type);
        if (bridge === undefined || !bridge.supported(type)) return '';
        return /;\s*codecs\s*=/i.test(type) ? 'probably' : 'maybe';
    });
    get(M, 'readyState', function () { return media(this).readyState; });
    get(M, 'seeking', function () { return media(this).seeking; });
    both(M, 'currentTime', function () { const s = media(this); return playing(s) ? position(s) : s.defaultTime; }, function (value) {
        const s = media(this);
        value = +value;
        if (!isFinite(value)) throw new TE("Failed to set the 'currentTime' property on 'HTMLMediaElement': The provided double value is non-finite.");
        if (playing(s)) seek(s, value); else s.defaultTime = value;
    });
    method(M, 'fastSeek', 1, function (time) {
        const s = media(this);
        time = +time;
        if (!isFinite(time)) throw new TE("Failed to execute 'fastSeek' on 'HTMLMediaElement': The provided double value is non-finite.");
        if (playing(s)) seek(s, time); else s.defaultTime = time;
    });
    get(M, 'duration', function () { const s = media(this); return playing(s) ? bridge.duration(s.ms) : NaN; });
    get(M, 'paused', function () { return media(this).paused; });
    get(M, 'ended', function () { return isEnded(media(this)); });
    function rate(name) {
        both(M, name, function () { return media(this)[name]; }, function (value) {
            const s = media(this);
            value = +value;
            if (!isFinite(value)) throw new TE("Failed to set the '" + name + "' property on 'HTMLMediaElement': The provided double value is non-finite.");
            if (s[name] !== value) {
                // A running clock goes on from where it is at the new rate.
                if (name === 'playbackRate' && s.running) { const t = position(s); addPlayed(s, s.anchorPos, t); s.position = t; s.anchorPos = t; s.anchorAt = now(); }
                s[name] = value; queue(s, 'ratechange');
                if (name === 'playbackRate' && s.ms !== null) bridge.rate(s.ms, value);
            }
        });
    }
    rate('defaultPlaybackRate'); rate('playbackRate');
    both(M, 'preservesPitch', function () { return media(this).preservesPitch; }, function (value) { media(this).preservesPitch = !!value; });
    function flag(i, name, attr) {
        both(i, name, function () { media(this, i === V); return apply(hasAttribute, this, [attr]); },
            function (value) { media(this, i === V); if (value) apply(setAttribute, this, [attr, '']); else apply(removeAttribute, this, [attr]); media(this, i === V); });
    }
    flag(M, 'autoplay', 'autoplay'); flag(M, 'loop', 'loop'); flag(M, 'controls', 'controls'); flag(M, 'defaultMuted', 'muted'); flag(V, 'playsInline', 'playsinline');
    flag(V, 'disablePictureInPicture', 'disablepictureinpicture'); flag(M, 'disableRemotePlayback', 'disableremoteplayback');
    method(M, 'play', 0, playMethod = function () {
        let s;
        try { s = media(this); } catch (e) { return P.reject(e); }
        if (s.error !== null && errorOf(s.error).code === 4) return P.reject(new DOMException('The element has no supported sources.', 'NotSupportedError'));
        let entry;
        const promise = new P((resolve, reject) => { entry = { resolve, reject }; });
        s.pending.push(entry);
        if (s.networkState === 0 && !s.selecting) select(s);
        if (isEnded(s)) seek(s, 0);
        s.autoplaying = false;
        // Playback was asked for: the file is wanted, all of it.
        s.wantAll = true;
        kick(s);
        if (s.paused) {
            s.paused = false;
            setPoster(s, false);
            queue(s, 'play');
            if (s.readyState <= 2) queue(s, 'waiting'); else notifyPlaying(s);
        } else if (s.readyState >= 3) later(() => resolvePlay(s), 0);
        monitor(s);
        return promise;
    });
    method(M, 'pause', 0, pauseMethod = function () {
        const s = media(this);
        if (s.networkState === 0 && !s.selecting) select(s);
        s.autoplaying = false;
        if (!s.paused) {
            s.paused = true;
            stop(s);
            later(() => { fire(s.el, 'timeupdate'); fire(s.el, 'pause'); reject(s, 'AbortError', 'The play() request was interrupted by a call to pause().'); }, 0);
        }
    });
    both(M, 'volume', function () { return media(this).volume; }, function (value) {
        const s = media(this);
        value = +value;
        if (!isFinite(value)) throw new TE("Failed to set the 'volume' property on 'HTMLMediaElement': The provided double value is non-finite.");
        if (value < 0 || value > 1) throw new DOMException("Failed to set the 'volume' property on 'HTMLMediaElement': The volume provided (" + value + ") is outside the range [0, 1].", 'IndexSizeError');
        setVolume(s, value);
    });
    both(M, 'muted', function () { return media(this).muted; }, function (value) { setMuted(media(this), !!value); });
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
    get(V, 'videoWidth', function () { const s = media(this, true); return s.readyState > 0 ? s.width : 0; });
    get(V, 'videoHeight', function () { const s = media(this, true); return s.readyState > 0 ? s.height : 0; });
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
    let bridge = context.get_data::<crate::mse::Bridge>().map_or(JsValue::undefined(), |b| b.0.clone().into());
    let given = [context.global_object().get(js_string!("DOMException"), context)?, bridge];
    let factory = context.eval(Source::from_bytes(SOURCE.as_bytes()))?;
    let Some(entries) = factory.as_object().map(|f| f.call(&JsValue::undefined(), &given, context)).transpose()?.and_then(|v| v.as_object()) else {
        return Ok(());
    };
    crate::members::install(&entries, context)
}
