//! Media Source Extensions (W3C): `MediaSource`, `SourceBuffer`,
//! `SourceBufferList`, and `URL.createObjectURL` / `revokeObjectURL`.
//!
//! The objects, their states and their events are the script below; what
//! appended bytes mean (the segment parser loop, coded frame processing,
//! the track buffers) is `browser_media::buffer`, reached through the
//! natives. A media element attaches through the bridge object, which
//! `mediael` receives: it looks a `blob:` URL up, attaches with a set of
//! hooks, and asks for the buffered ranges and the duration.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use boa_engine::object::builtins::JsArray;
use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
use boa_engine::{Context, JsArgs, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, Source, js_string};
use browser_dom::NodeId;
use browser_media::buffer::{Mode, SourceBuffer};
use browser_media::mp4::TrackKind;
use browser_media::player::Player;

use crate::fetch::{CredentialsMode, NetResponseHead, RequestMode};
use crate::mediafile::{self, MediaFile, Parts};

/// The source buffers of the page, by the id the script side holds.
#[derive(Debug, Default)]
struct MseState {
    next: u32,
    buffers: HashMap<u32, SourceBuffer>,
    /// The players of attached sources, each with the element it
    /// plays in.
    players: HashMap<u32, (Option<NodeId>, Player)>,
    /// What changed for the tab since it last asked, in order.
    updates: Vec<VideoUpdate>,
    /// The file sources of media elements (`mediafile`), and which of
    /// them each network request under way is for.
    files: HashMap<u32, MediaFile>,
    requests: HashMap<u64, u32>,
    /// How many media elements delay the document's load event now
    /// (HTML's delaying-the-load-event flag).
    delaying: i32,
    /// The elements with `controls`, each with what the tab's drawing
    /// of them reads and does (`mediael`'s panel). Kept while the
    /// document lives.
    controls: HashMap<NodeId, JsObject>,
}

/// True while a media element delays the document's load event.
pub(crate) fn delaying(context: &Context) -> bool {
    context.get_data::<SharedMse>().is_some_and(|s| s.borrow().delaying > 0)
}

impl MseState {
    fn parts(&mut self) -> Parts<'_> {
        Parts { files: &mut self.files, requests: &mut self.requests, players: &self.players }
    }
}

/// What the tab draws of a media element changed.
#[derive(Debug, Clone)]
pub enum VideoUpdate {
    /// The element's natural size (`videoWidth` by `videoHeight`); zero
    /// by zero when it has none.
    Size(NodeId, u32, u32),
    /// The picture to show now: its width, height and RGBA bytes.
    Frame(NodeId, u32, u32, std::sync::Arc<Vec<u8>>),
    /// The element plays nothing any more: no picture, no size.
    Gone(NodeId),
    /// The element's show poster flag (HTML §4.8.11.5) was set or
    /// unset: with it set, a `<video>` shows its poster when it has one.
    Poster(NodeId, bool),
    /// A `<video>`'s poster: the resolved URL of its `poster` attribute,
    /// none without one.
    PosterUrl(NodeId, Option<url::Url>),
    /// The element has `controls` now, or has them no more.
    Controls(NodeId, bool),
}

/// What a media element's controls show (`ScriptHost::media_controls`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MediaControls {
    pub paused: bool,
    pub ended: bool,
    /// The playback position and the duration (`NaN` when not known,
    /// infinite for a stream), in seconds.
    pub time: f64,
    pub duration: f64,
    pub volume: f64,
    pub muted: bool,
    /// A `<video>` (an `<audio>` otherwise).
    pub video: bool,
    pub ready_state: u8,
    /// Playback waits for data (a seek under way, or nothing to play at
    /// the position while not paused).
    pub waiting: bool,
    pub error: bool,
    /// The buffered ranges, in seconds.
    pub buffered: Vec<(f64, f64)>,
}

/// What the user did with a media element's controls.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MediaAction {
    /// Play when paused or ended, else pause.
    TogglePlay,
    /// Move to a position, in seconds.
    Seek(f64),
    /// Set the volume, 0 to 1 (and unmute, above 0).
    Volume(f64),
    ToggleMute,
}

/// What the controls of the elements that have them show now. No tree
/// is read: the document need not be lent.
pub(crate) fn media_controls(context: &mut Context) -> Vec<(NodeId, MediaControls)> {
    let Some(shared) = context.get_data::<SharedMse>().cloned() else { return Vec::new() };
    let panels: Vec<(NodeId, JsObject)> = shared.borrow().controls.iter().map(|(node, panel)| (*node, panel.clone())).collect();
    let mut out = Vec::new();
    for (node, panel) in panels {
        let Ok(state) = panel.get(js_string!("state"), context) else { continue };
        let Some(state) = state.as_object() else { continue };
        let Ok(values) = state.call(&panel.clone().into(), &[], context) else { continue };
        let Some(values) = values.as_object() else { continue };
        let mut list = Vec::new();
        let length = values.get(js_string!("length"), context).ok().and_then(|v| v.as_number()).unwrap_or(0.0) as u32;
        for index in 0..length {
            list.push(values.get(index, context).ok().and_then(|v| v.as_number()).unwrap_or(f64::NAN));
        }
        if list.len() < 10 {
            continue;
        }
        out.push((
            node,
            MediaControls {
                paused: list[0] != 0.0,
                ended: list[1] != 0.0,
                time: list[2],
                duration: list[3],
                volume: list[4],
                muted: list[5] != 0.0,
                video: list[6] != 0.0,
                ready_state: list[7] as u8,
                waiting: list[8] != 0.0,
                error: list[9] != 0.0,
                buffered: list[10..].chunks_exact(2).map(|r| (r[0], r[1])).collect(),
            },
        ));
    }
    out
}

/// Carry out what the user did with the controls of `node` (a task: the
/// document must be lent). The errors of what ran come back.
pub(crate) fn media_act(context: &mut Context, node: NodeId, action: MediaAction) -> Option<boa_engine::JsError> {
    let panel = context.get_data::<SharedMse>()?.borrow().controls.get(&node).cloned()?;
    let act = panel.get(js_string!("act"), context).ok()?.as_object()?;
    let (kind, value) = match action {
        MediaAction::TogglePlay => (0, 0.0),
        MediaAction::Seek(time) => (1, time),
        MediaAction::Volume(volume) => (2, volume),
        MediaAction::ToggleMute => (3, 0.0),
    };
    act.call(&panel.clone().into(), &[kind.into(), value.into()], context).err()
}

/// True when the request `id` is a media element's for its resource.
pub(crate) fn is_media_request(context: &Context, id: u64) -> bool {
    context.get_data::<SharedMse>().is_some_and(|s| s.borrow().requests.contains_key(&id))
}

/// What the network answered to a media element's request.
pub(crate) enum MediaEvent<'a> {
    Response(&'a NetResponseHead),
    Data(&'a [u8]),
    Done,
    Failed,
}

/// Hand a network event of a media element's request to its file
/// source. No script runs. True when an element has something to hear
/// (`settle`).
pub(crate) fn media_event(context: &mut Context, id: u64, event: MediaEvent<'_>) -> bool {
    let (Some(shared), Ok(net)) = (context.get_data::<SharedMse>().cloned(), crate::fetch::net(context)) else { return false };
    let mut state = shared.borrow_mut();
    let mut net = net.borrow_mut();
    match event {
        MediaEvent::Response(head) => mediafile::response(state.parts(), id, head, &mut net),
        MediaEvent::Data(bytes) => {
            mediafile::data(state.parts(), id, bytes, &mut net);
        }
        MediaEvent::Done => mediafile::done(state.parts(), id, &mut net),
        MediaEvent::Failed => mediafile::failed(state.parts(), id, &mut net),
    }
    mediafile::has_news(&state.files)
}

/// True when a media element has something to hear of its file source.
pub(crate) fn media_pending(context: &Context) -> bool {
    context.get_data::<SharedMse>().is_some_and(|s| mediafile::has_news(&s.borrow().files))
}

/// Tell the media elements what they have to hear: the ones the tree
/// noted are looked at (their algorithms run as if a script had), and
/// each file source's news goes to its element's hook. The errors of
/// what ran come back.
pub(crate) fn settle(context: &mut Context) -> Vec<boa_engine::JsError> {
    let mut errors = Vec::new();
    let Some(bridge) = context.get_data::<Bridge>().cloned() else { return errors };
    // Bounded: what the elements do can make more to hear.
    for _ in 0..64 {
        let noted = crate::dom::dom(context).map(|dom| dom.borrow_mut().doc.media_noted()).unwrap_or_default();
        let news = context.get_data::<SharedMse>().cloned().map(|s| mediafile::take_news(&mut s.borrow_mut().files)).unwrap_or_default();
        if noted.is_empty() && news.is_empty() {
            break;
        }
        let touch = bridge.0.get(js_string!("touch"), context).ok().and_then(|v| v.as_object());
        for node in noted {
            if let (Some(touch), Ok(element)) = (&touch, crate::dom::wrap(node, context))
                && let Err(e) = touch.call(&JsValue::undefined(), &[element], context)
            {
                errors.push(e);
            }
            // Heard, whatever the element made of it.
            if let Ok(dom) = crate::dom::dom(context) {
                dom.borrow_mut().doc.take_media_note(node);
            }
        }
        for (hook, what, a, b) in news {
            if let Err(e) = hook.call(&JsValue::undefined(), &[what.into(), a.into(), b.into()], context) {
                errors.push(e);
            }
        }
    }
    errors
}

/// Whether a player has pictures coming (the tab keeps its frame loop
/// going while one does).
pub(crate) fn wants_frames(context: &Context) -> bool {
    context.get_data::<SharedMse>().is_some_and(|s| s.borrow().players.values().any(|(node, p)| node.is_some() && p.wants_frames()))
}

/// The changes since they were last taken: sizes and removals as they
/// happened, then each player's picture when it is a new one.
pub(crate) fn take_updates(context: &Context) -> Vec<VideoUpdate> {
    let Some(shared) = context.get_data::<SharedMse>() else { return Vec::new() };
    let mut state = shared.borrow_mut();
    let mut out = std::mem::take(&mut state.updates);
    for (node, player) in state.players.values() {
        if let (Some(node), Some(frame)) = (node, player.take_frame()) {
            out.push(VideoUpdate::Frame(*node, frame.width, frame.height, frame.rgba.clone()));
        }
    }
    out
}

type SharedMse = Rc<RefCell<MseState>>;

/// The bridge object `mediael` attaches through.
#[derive(Debug, Clone)]
pub(crate) struct Bridge(pub(crate) JsObject);

const SOURCE: &str = r#"(function (DOMException, nSupported, nCreate, nDrop, nEvict, nAppend, nBuffered, nRemove, nReset, nSet, nGet, nPlayer, nSources, nOp, nFile) {
    'use strict';
    const TE = TypeError, apply = Reflect.apply, WM = WeakMap, M = Map;
    const wmGet = WM.prototype.get, wmSet = WM.prototype.set, wmHas = WM.prototype.has;
    const mapGet = M.prototype.get, mapSet = M.prototype.set, mapDelete = M.prototype.delete;
    const dispatch = EventTarget.prototype.dispatchEvent, addListener = EventTarget.prototype.addEventListener;
    const Ev = Event, ET = EventTarget, later = setTimeout, U8 = Uint8Array, AB = ArrayBuffer, DV = DataView;
    const isView = AB.isView, u8Slice = U8.prototype.slice, arrayValues = Array.prototype.values;
    const viewBuffer = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(U8.prototype), 'buffer').get;
    const viewOffset = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(U8.prototype), 'byteOffset').get;
    const viewLength = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(U8.prototype), 'byteLength').get;
    const dvBuffer = Object.getOwnPropertyDescriptor(DV.prototype, 'buffer').get;
    const dvOffset = Object.getOwnPropertyDescriptor(DV.prototype, 'byteOffset').get;
    const dvLength = Object.getOwnPropertyDescriptor(DV.prototype, 'byteLength').get;
    // A version 4 UUID (`crypto.randomUUID` is not there in a context
    // that is not secure; `getRandomValues` always is).
    const randomValues = crypto.getRandomValues.bind(crypto);
    function randomUUID() {
        const b = randomValues(new U8(16));
        b[6] = (b[6] & 0x0F) | 0x40; b[8] = (b[8] & 0x3F) | 0x80;
        let out = '';
        for (let i = 0; i < 16; i++) { out += (b[i] < 16 ? '0' : '') + b[i].toString(16); if (i === 3 || i === 5 || i === 7 || i === 9) out += '-'; }
        return out;
    }
    const isObject = v => v !== null && (typeof v === 'object' || typeof v === 'function');
    const has = (map, key) => isObject(key) && apply(wmHas, map, [key]);
    const sources = new WM(), buffers = new WM(), lists = new WM(), urls = new M();
    let protos = null;
    const bridge = { ranges: null };
    const illegal = () => new TE('Illegal invocation');
    const sourceOf = o => { if (!has(sources, o)) throw illegal(); return apply(wmGet, sources, [o]); };
    const bufferOf = o => { if (!has(buffers, o)) throw illegal(); return apply(wmGet, buffers, [o]); };
    const listOf = o => { if (!has(lists, o)) throw illegal(); return apply(wmGet, lists, [o]); };
    const fire = (target, name) => { try { apply(dispatch, target, [new Ev(name)]); } catch (e) { later(() => { throw e; }, 0); } };
    const queue = (target, name) => later(() => fire(target, name), 0);
    const state = (where, message) => new DOMException(where + ': ' + message, 'InvalidStateError');
    const protoFor = (target, name) => { const p = isObject(target) ? target.prototype : null; return isObject(p) ? p : protos[name]; };

    // ----- SourceBufferList -----

    function makeList() {
        const obj = Object.setPrototypeOf(new ET(), protos.SourceBufferList);
        const l = { obj, items: [], shown: 0, handlers: {} };
        apply(wmSet, lists, [obj, l]);
        return l;
    }
    // The list's indexed properties, after its items changed.
    function sync(l) {
        for (let i = 0; i < l.shown; i++) delete l.obj[i];
        for (let i = 0; i < l.items.length; i++) Object.defineProperty(l.obj, i, { value: l.items[i].obj, enumerable: true, configurable: true });
        l.shown = l.items.length;
    }
    function listAdd(l, b) { l.items.push(b); sync(l); queue(l.obj, 'addsourcebuffer'); }
    function listRemove(l, b) {
        const at = l.items.indexOf(b);
        if (at < 0) return false;
        l.items.splice(at, 1); sync(l); queue(l.obj, 'removesourcebuffer');
        return true;
    }

    // ----- MediaSource -----

    function makeSource(proto) {
        const obj = Object.setPrototypeOf(new ET(), proto);
        const m = { obj, readyState: 'closed', duration: NaN, list: makeList(), active: makeList(), host: null, live: null, handlers: {}, width: 0, height: 0, player: 0 };
        apply(wmSet, sources, [obj, m]);
        return m;
    }
    function constructMediaSource() { return makeSource(protoFor(this, 'MediaSource')).obj; }
    // The player of an attached source plays from its active buffers.
    function playFrom(m) {
        if (m.player === 0) return;
        const ids = [];
        for (const b of m.active.items) ids.push(b.id);
        nSources(m.player, ids);
    }
    const anyUpdating = m => { for (const b of m.list.items) if (b.updating) return true; return false; };
    // The highest end time over every source buffer.
    function highestEnd(m) { let end = 0; for (const b of m.list.items) end = Math.max(end, nGet(b.id, 5)); return end; }
    // The duration change algorithm.
    function changeDuration(m, value, where) {
        if (m.duration === value) return;
        const highest = highestEnd(m);
        if (where !== null && value < highest) throw state(where, 'Setting duration below the highest presentation timestamp of any buffered coded frames is disallowed. Instead, first do asynchronous remove(newDuration, oldDuration) on all sourceBuffers, where newDuration < oldDuration.');
        m.duration = Math.max(value, highest);
        if (m.host !== null) m.host.durationChanged();
    }
    // An appended or removed range reopens an ended source.
    function reopen(m) {
        if (m.readyState !== 'ended') return;
        m.readyState = 'open';
        if (m.player !== 0) nOp(m.player, 7, 0);
        queue(m.obj, 'sourceopen');
    }
    // The end of stream algorithm.
    function endOfStream(m, error) {
        m.readyState = 'ended';
        if (m.player !== 0) nOp(m.player, 7, 1);
        queue(m.obj, 'sourceended');
        if (error === undefined) {
            changeDuration(m, highestEnd(m), null);
            if (m.host !== null) m.host.monitor();
        } else if (m.host !== null) m.host.fail(error === 'network' ? 2 : 3);
    }
    function removeBuffer(m, b) {
        if (b.updating) {
            b.generation++; b.updating = false;
            queue(b.obj, 'abort'); queue(b.obj, 'updateend');
        }
        const wasActive = listRemove(m.active, b);
        listRemove(m.list, b);
        b.m = null;
        if (wasActive) playFrom(m);
        nDrop(b.id);
    }
    // Detaching from a media element.
    function detach(m) {
        if (m.readyState === 'closed') return;
        m.readyState = 'closed';
        m.duration = NaN;
        m.host = null;
        m.width = 0; m.height = 0;
        if (m.player !== 0) { nOp(m.player, 6, 0); m.player = 0; }
        for (const b of m.list.items.slice()) removeBuffer(m, b);
        queue(m.obj, 'sourceclose');
    }
    const intersect = (a, b) => {
        const out = [];
        let i = 0, j = 0;
        while (i < a.length && j < b.length) {
            const start = Math.max(a[i][0], b[j][0]), end = Math.min(a[i][1], b[j][1]);
            if (start < end) out.push([start, end]);
            if (a[i][1] < b[j][1]) i++; else j++;
        }
        return out;
    };
    const pairs = flat => { const out = []; for (let i = 0; i + 1 < flat.length; i += 2) out.push([flat[i], flat[i + 1]]); return out; };
    // `HTMLMediaElement.buffered` of the element a source is attached to.
    function mediaBuffered(m) {
        const active = m.active.items;
        if (active.length === 0) return [];
        const each = [];
        let highest = 0;
        for (const b of active) {
            const r = pairs(nBuffered(b.id, false));
            each.push(r);
            if (r.length > 0) highest = Math.max(highest, r[r.length - 1][1]);
        }
        let out = [[0, highest]];
        for (const r of each) {
            if (m.readyState === 'ended' && r.length > 0) r[r.length - 1][1] = highest;
            out = intersect(out, r);
        }
        return out;
    }
    bridge.lookup = url => { const o = apply(mapGet, urls, [url]); return o !== undefined && has(sources, o) ? apply(wmGet, sources, [o]) : null; };
    bridge.play = (m, position) => { if (m.player !== 0) nOp(m.player, 0, position); };
    bridge.pause = m => { if (m.player !== 0) nOp(m.player, 1, 0); };
    bridge.seek = (m, position) => { if (m.player !== 0) nOp(m.player, 2, position); };
    bridge.time = m => m.player !== 0 ? nOp(m.player, 3, 0) : 0;
    bridge.rate = (m, rate) => { if (m.player !== 0) nOp(m.player, 4, rate); };
    bridge.volume = (m, volume) => { if (m.player !== 0) nOp(m.player, 5, volume); };
    bridge.sized = (m, width, height) => { if (m.player !== 0) nOp(m.player, 8, Math.min(width, 65535) * 65536 + Math.min(height, 65535)); };
    bridge.attach = (m, host, element) => {
        if (m.readyState !== 'closed') return false;
        m.host = host;
        m.player = nPlayer(element);
        m.readyState = 'open';
        queue(m.obj, 'sourceopen');
        return true;
    };
    // ----- a file source (a URL, or a blob's object URL) -----
    //
    // It stands where a MediaSource does for the element: the same
    // fields (`player`, `host`, `duration`, `readyState`, `live`, the
    // size), with `file` naming the reader the natives hold.
    function news(f, what, a, b) {
        const host = f.host;
        if (host === null) return;
        if (what === 0) { f.width = a; f.height = b; f.duration = nFile(4, f.file); host.metadata(); }
        else if (what === 1) { f.duration = nFile(4, f.file); host.durationChanged(); }
        else if (what === 2) host.fail(a);
        else if (what === 3) host.monitor();
        else { f.readyState = a === 1 ? 'ended' : 'open'; host.monitor(); }
    }
    function fileSource(host, opened) {
        if (opened === null) return null;
        const f = { file: opened[0], player: opened[1], host, duration: NaN, readyState: 'open', live: null, width: 0, height: 0 };
        return f;
    }
    function hookOf(holder) { return (what, a, b) => { if (holder.f !== null) news(holder.f, what, a, b); }; }
    bridge.open = (url, cors, host, element) => {
        const holder = { f: null };
        holder.f = fileSource(host, nFile(0, element, url, cors, hookOf(holder)));
        return holder.f;
    };
    // The blob an object URL names, when it names one.
    bridge.blob = url => { const o = apply(mapGet, urls, [url]); return o !== undefined && !has(sources, o) ? o : null; };
    bridge.openBlob = (blob, host, element) => {
        const holder = { f: null };
        holder.f = fileSource(host, nFile(6, element, blob, hookOf(holder)));
        return holder.f;
    };
    bridge.drive = (f, position, appetite, watch) => nFile(2, f.file, position, appetite, watch);
    bridge.quiet = f => nFile(5, f.file);
    bridge.poster = (element, show) => { nFile(7, element, show); };
    bridge.note = element => nFile(8, element);
    bridge.delaying = delta => { nFile(9, delta); };
    bridge.posterUrl = (element, url) => { nFile(10, element, url); };
    bridge.controls = (element, panel) => { nFile(11, element, panel); };
    bridge.touch = null;
    bridge.detach = m => {
        if (m.file === undefined) { detach(m); return; }
        if (m.readyState === 'closed') return;
        m.readyState = 'closed'; m.host = null; m.duration = NaN; m.width = 0; m.height = 0; m.player = 0;
        nFile(1, m.file);
    };
    bridge.buffered = m => m.file === undefined ? mediaBuffered(m) : pairs(nFile(3, m.file));
    bridge.duration = m => m.duration;
    bridge.ended = m => m.readyState === 'ended';
    bridge.live = m => m.live;
    bridge.size = m => [m.width, m.height];
    bridge.supported = type => nSupported(type);

    const out = [];
    const get = (i, name, f) => out.push([i, name, f, undefined, undefined, 0, true]);
    const both = (i, name, f, set) => out.push([i, name, f, set, undefined, 0, true]);
    const method = (i, name, length, f) => out.push([i, name, undefined, undefined, f, length, true]);
    // An event handler attribute: its listener sits where the first
    // handler was set and calls whichever handler is there now.
    function handler(i, type, stateOf) {
        both(i, 'on' + type, function () { const h = stateOf(this).handlers[type]; return h === undefined ? null : h; }, function (value) {
            const s = stateOf(this);
            const first = !(type in s.handlers);
            s.handlers[type] = isObject(value) ? value : null;
            if (first) apply(addListener, this, [type, function (event) { const h = s.handlers[type]; if (typeof h === 'function') return apply(h, this, [event]); }]);
        });
    }
    const args = (given, n, where) => { if (given < n) throw new TE(where + ': ' + n + ' argument' + (n === 1 ? '' : 's') + ' required, but only ' + given + ' present.'); };

    get('MediaSource', 'sourceBuffers', function () { return sourceOf(this).list.obj; });
    get('MediaSource', 'activeSourceBuffers', function () { return sourceOf(this).active.obj; });
    get('MediaSource', 'readyState', function () { return sourceOf(this).readyState; });
    both('MediaSource', 'duration', function () { const m = sourceOf(this); return m.readyState === 'closed' ? NaN : m.duration; }, function (value) {
        const m = sourceOf(this), where = "Failed to set the 'duration' property on 'MediaSource'";
        value = +value;
        if (value < 0 || value !== value) throw new TE(where + ': The provided double value is ' + (value !== value ? 'non-finite' : 'negative') + '.');
        if (m.readyState !== 'open') throw state(where, "The MediaSource's readyState is not 'open'.");
        if (anyUpdating(m)) throw state(where, "The 'updating' attribute is true on one or more of this MediaSource's SourceBuffers.");
        changeDuration(m, value, where);
    });
    for (const type of ['sourceopen', 'sourceended', 'sourceclose']) handler('MediaSource', type, sourceOf);
    method('MediaSource', 'addSourceBuffer', 1, function (type) {
        const m = sourceOf(this), where = "Failed to execute 'addSourceBuffer' on 'MediaSource'";
        args(arguments.length, 1, where);
        type = String(type);
        if (type === '') throw new TE(where + ': The type provided is empty.');
        if (!nSupported(type)) throw new DOMException(where + ": The type provided ('" + type + "') is unsupported.", 'NotSupportedError');
        if (m.readyState !== 'open') throw state(where, "The MediaSource's readyState is not 'open'.");
        const obj = Object.setPrototypeOf(new ET(), protos.SourceBuffer);
        const b = { obj, id: nCreate(), m, updating: false, removing: false, generation: 0, gotInit: false, handlers: {}, mode: 'segments', windowStart: 0, windowEnd: Infinity };
        apply(wmSet, buffers, [obj, b]);
        listAdd(m.list, b);
        return obj;
    });
    method('MediaSource', 'removeSourceBuffer', 1, function (sourceBuffer) {
        const m = sourceOf(this), where = "Failed to execute 'removeSourceBuffer' on 'MediaSource'";
        args(arguments.length, 1, where);
        if (!has(buffers, sourceBuffer)) throw new TE(where + ": parameter 1 is not of type 'SourceBuffer'.");
        const b = apply(wmGet, buffers, [sourceBuffer]);
        if (b.m !== m) throw new DOMException(where + ': The SourceBuffer provided is not contained in this MediaSource.', 'NotFoundError');
        removeBuffer(m, b);
        if (m.host !== null) m.host.monitor();
    });
    method('MediaSource', 'endOfStream', 0, function (error) {
        const m = sourceOf(this), where = "Failed to execute 'endOfStream' on 'MediaSource'";
        if (error !== undefined) {
            error = String(error);
            if (error !== 'network' && error !== 'decode') throw new TE(where + ": The provided value '" + error + "' is not a valid enum value of type EndOfStreamError.");
        }
        if (m.readyState !== 'open') throw state(where, "The MediaSource's readyState is not 'open'.");
        if (anyUpdating(m)) throw state(where, "The 'updating' attribute is true on one or more of this MediaSource's SourceBuffers.");
        endOfStream(m, error);
    });
    method('MediaSource', 'setLiveSeekableRange', 2, function (start, end) {
        const m = sourceOf(this), where = "Failed to execute 'setLiveSeekableRange' on 'MediaSource'";
        args(arguments.length, 2, where);
        start = +start; end = +end;
        if (!isFinite(start) || !isFinite(end)) throw new TE(where + ': The provided double value is non-finite.');
        if (m.readyState !== 'open') throw state(where, "The MediaSource's readyState is not 'open'.");
        if (start < 0 || start > end) throw new TE(where + ": The 'start' value is negative or greater than the 'end' value.");
        m.live = [start, end];
    });
    method('MediaSource', 'clearLiveSeekableRange', 0, function () {
        const m = sourceOf(this);
        if (m.readyState !== 'open') throw state("Failed to execute 'clearLiveSeekableRange' on 'MediaSource'", "The MediaSource's readyState is not 'open'.");
        m.live = null;
    });
    function isTypeSupported(type) {
        args(arguments.length, 1, "Failed to execute 'isTypeSupported' on 'MediaSource'");
        type = String(type);
        return type !== '' && nSupported(type);
    }

    // ----- SourceBuffer -----

    const attached = (b, where) => { if (b.m === null) throw state(where, 'This SourceBuffer has been removed from the parent media source.'); };
    const idle = (b, where) => { attached(b, where); if (b.updating) throw state(where, 'This SourceBuffer is still processing an \'appendBuffer\' or \'remove\' operation.'); };
    both('SourceBuffer', 'mode', function () { return bufferOf(this).mode; }, function (value) {
        const b = bufferOf(this), where = "Failed to set the 'mode' property on 'SourceBuffer'";
        value = String(value);
        if (value !== 'segments' && value !== 'sequence') return;
        idle(b, where);
        reopen(b.m);
        if (nGet(b.id, 4)) throw state(where, 'The mode cannot be changed while the SourceBuffer is parsing a media segment.');
        b.mode = value;
        nSet(b.id, 0, value === 'sequence' ? 1 : 0);
    });
    get('SourceBuffer', 'updating', function () { return bufferOf(this).updating; });
    get('SourceBuffer', 'buffered', function () {
        const b = bufferOf(this);
        attached(b, "Failed to read the 'buffered' property from 'SourceBuffer'");
        return bridge.ranges(pairs(nBuffered(b.id, b.m.readyState === 'ended')));
    });
    both('SourceBuffer', 'timestampOffset', function () { const b = bufferOf(this); return b.m === null ? 0 : nGet(b.id, 1); }, function (value) {
        const b = bufferOf(this), where = "Failed to set the 'timestampOffset' property on 'SourceBuffer'";
        value = +value;
        if (!isFinite(value)) throw new TE(where + ': The provided double value is non-finite.');
        idle(b, where);
        reopen(b.m);
        if (nGet(b.id, 4)) throw state(where, 'The timestamp offset may not be set while the SourceBuffer\'s append state is \'PARSING_MEDIA_SEGMENT\'.');
        nSet(b.id, 1, value);
    });
    both('SourceBuffer', 'appendWindowStart', function () { return bufferOf(this).windowStart; }, function (value) {
        const b = bufferOf(this), where = "Failed to set the 'appendWindowStart' property on 'SourceBuffer'";
        value = +value;
        if (!isFinite(value)) throw new TE(where + ': The provided double value is non-finite.');
        idle(b, where);
        if (value < 0 || value >= b.windowEnd) throw new TE(where + ': The value provided (' + value + ') is outside the range [0, ' + b.windowEnd + ').');
        b.windowStart = value;
        nSet(b.id, 2, value);
    });
    both('SourceBuffer', 'appendWindowEnd', function () { return bufferOf(this).windowEnd; }, function (value) {
        const b = bufferOf(this), where = "Failed to set the 'appendWindowEnd' property on 'SourceBuffer'";
        value = +value;
        idle(b, where);
        if (value !== value) throw new TE(where + ': The value provided is NaN.');
        if (value <= b.windowStart) throw new TE(where + ': The value provided (' + value + ') is less than or equal to the minimum value (' + b.windowStart + ').');
        b.windowEnd = value;
        nSet(b.id, 3, value);
    });
    for (const type of ['updatestart', 'update', 'updateend', 'error', 'abort']) handler('SourceBuffer', type, bufferOf);
    // The bytes of a BufferSource, copied.
    function copyOf(data, where) {
        if (data instanceof AB) return new U8(data.slice(0));
        if (isView(data)) {
            const dv = data instanceof DV;
            const buffer = apply(dv ? dvBuffer : viewBuffer, data, []), offset = apply(dv ? dvOffset : viewOffset, data, []), length = apply(dv ? dvLength : viewLength, data, []);
            return apply(u8Slice, new U8(buffer, offset, length), []);
        }
        throw new TE(where + ': The provided value is not of type \'(ArrayBuffer or ArrayBufferView)\'.');
    }
    // The append error algorithm.
    function appendError(b) {
        nReset(b.id);
        b.updating = false;
        queue(b.obj, 'error');
        queue(b.obj, 'updateend');
        if (b.m !== null && b.m.readyState === 'open') endOfStream(b.m, 'decode');
    }
    method('SourceBuffer', 'appendBuffer', 1, function (data) {
        const b = bufferOf(this), where = "Failed to execute 'appendBuffer' on 'SourceBuffer'";
        args(arguments.length, 1, where);
        const bytes = copyOf(data, where);
        // The prepare append algorithm.
        idle(b, where);
        const m = b.m;
        if (m.host !== null && m.host.errored()) throw state(where, 'The HTMLMediaElement.error attribute is not null.');
        reopen(m);
        if (nEvict(b.id, m.host === null ? 0 : m.host.time(), bytes.length)) throw new DOMException(where + ': The SourceBuffer is full, and cannot free space to append additional buffers.', 'QuotaExceededError');
        b.updating = true;
        queue(b.obj, 'updatestart');
        const generation = b.generation;
        later(() => {
            if (generation !== b.generation || b.m === null) return;
            // [code, end, inits..., each (first, duration, tracks, each (kind, width, height))]
            const r = nAppend(b.id, bytes);
            if (r[0] !== 0) { appendError(b); return; }
            let at = 3;
            for (let i = 0; i < r[2]; i++) {
                const duration = r[at + 1], tracks = r[at + 2];
                at += 3;
                for (let t = 0; t < tracks; t++) {
                    if (r[at] === 0 && r[at + 1] > 0) { m.width = r[at + 1]; m.height = r[at + 2]; }
                    at += 3;
                }
                if (m.duration !== m.duration) changeDuration(m, duration < 0 ? Infinity : duration, null);
                if (!b.gotInit) {
                    b.gotInit = true;
                    listAdd(m.active, b);
                    playFrom(m);
                    let all = true;
                    for (const other of m.list.items) if (!other.gotInit) all = false;
                    if (all && m.host !== null) m.host.metadata();
                } else if (m.host !== null) m.host.resized();
            }
            if (r[1] >= 0 && r[1] > m.duration) changeDuration(m, r[1], null);
            b.updating = false;
            queue(b.obj, 'update');
            queue(b.obj, 'updateend');
            if (m.host !== null) m.host.monitor();
        }, 0);
    });
    method('SourceBuffer', 'abort', 0, function () {
        const b = bufferOf(this), where = "Failed to execute 'abort' on 'SourceBuffer'";
        attached(b, where);
        if (b.m.readyState !== 'open') throw state(where, "The parent media source's readyState is not 'open'.");
        if (b.removing) throw state(where, 'Aborting asynchronous remove() operation is disallowed.');
        if (b.updating) {
            b.generation++; b.updating = false;
            queue(b.obj, 'abort'); queue(b.obj, 'updateend');
        }
        nReset(b.id);
        b.windowStart = 0; b.windowEnd = Infinity;
        nSet(b.id, 2, 0); nSet(b.id, 3, Infinity);
    });
    method('SourceBuffer', 'changeType', 1, function (type) {
        const b = bufferOf(this), where = "Failed to execute 'changeType' on 'SourceBuffer'";
        args(arguments.length, 1, where);
        type = String(type);
        if (type === '') throw new TE(where + ': The type provided is empty');
        idle(b, where);
        if (!nSupported(type)) throw new DOMException(where + ": The type provided ('" + type + "') is unsupported.", 'NotSupportedError');
        reopen(b.m);
        nReset(b.id);
    });
    method('SourceBuffer', 'remove', 2, function (start, end) {
        const b = bufferOf(this), where = "Failed to execute 'remove' on 'SourceBuffer'";
        args(arguments.length, 2, where);
        start = +start; end = +end;
        if (!isFinite(start)) throw new TE(where + ': The provided double value is non-finite.');
        idle(b, where);
        const m = b.m;
        if (m.duration !== m.duration) throw new TE(where + ': The duration is NaN.');
        if (start < 0 || start > m.duration) throw new TE(where + ': The start provided (' + start + ') is outside the range (0, ' + m.duration + ').');
        if (end <= start || end !== end) throw new TE(where + ': The end provided (' + end + ') must be greater than the start provided (' + start + ').');
        reopen(m);
        b.updating = true; b.removing = true;
        queue(b.obj, 'updatestart');
        later(() => {
            b.removing = false;
            if (b.m === null) return;
            nRemove(b.id, start, end);
            b.updating = false;
            queue(b.obj, 'update');
            queue(b.obj, 'updateend');
            if (m.host !== null) m.host.monitor();
        }, 0);
    });

    get('SourceBufferList', 'length', function () { return listOf(this).items.length; });
    for (const type of ['addsourcebuffer', 'removesourcebuffer']) handler('SourceBufferList', type, listOf);

    // ----- object URLs -----

    function createObjectURL(object) {
        args(arguments.length, 1, "Failed to execute 'createObjectURL' on 'URL'");
        if (!has(sources, object) && !(object instanceof Blob)) throw new TE("Failed to execute 'createObjectURL' on 'URL': Overload resolution failed.");
        const origin = location.origin;
        const url = 'blob:' + (origin === 'null' ? 'null' : origin) + '/' + randomUUID();
        apply(mapSet, urls, [url, object]);
        return url;
    }
    function revokeObjectURL(url) {
        args(arguments.length, 1, "Failed to execute 'revokeObjectURL' on 'URL'");
        apply(mapDelete, urls, [String(url)]);
    }

    return {
        entries: out, bridge,
        constructors: { MediaSource: constructMediaSource },
        statics: { isTypeSupported, createObjectURL, revokeObjectURL },
        init: given => { protos = given; Object.defineProperty(protos.SourceBufferList, Symbol.iterator, { value: arrayValues, writable: true, configurable: true }); },
    };
})"#;

type Native = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;

fn trampoline(this: &JsValue, args: &[JsValue], function: &JsObject, context: &mut Context) -> JsResult<JsValue> {
    function.call(this, args, context)
}

fn shared(context: &mut Context) -> JsResult<SharedMse> {
    context.get_data::<SharedMse>().cloned().ok_or_else(|| JsNativeError::typ().with_message("no media source state").into())
}

fn id_arg(args: &[JsValue], context: &mut Context) -> JsResult<u32> {
    args.get_or_undefined(0).to_u32(context)
}

fn supported(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let mime = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    Ok(browser_media::types::supported(&mime).into())
}

fn create(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shared = shared(context)?;
    let mut state = shared.borrow_mut();
    state.next += 1;
    let id = state.next;
    state.buffers.insert(id, SourceBuffer::new());
    Ok(id.into())
}

fn drop_buffer(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, context)?;
    shared(context)?.borrow_mut().buffers.remove(&id);
    Ok(JsValue::undefined())
}

/// `evict(id, currentTime, incoming)`: true when the buffer stays full.
fn evict(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, context)?;
    let time = args.get_or_undefined(1).to_number(context)?;
    let incoming = args.get_or_undefined(2).to_number(context)?.max(0.0) as usize;
    let shared = shared(context)?;
    let mut state = shared.borrow_mut();
    Ok(state.buffers.get_mut(&id).is_some_and(|b| b.evict(time, incoming)).into())
}

/// `append(id, bytes)`: `[code, end, inits, each (first, duration,
/// tracks, each (kind, width, height))]`; code 1 is an append error,
/// `end` and a duration are -1 when there is none.
fn append(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, context)?;
    let bytes = match args.get_or_undefined(1).as_object() {
        Some(o) => crate::fonts::buffer_bytes(&o, context)?.unwrap_or_default(),
        None => Vec::new(),
    };
    let shared = shared(context)?;
    let result = shared.borrow_mut().buffers.get_mut(&id).map(|b| b.append(&bytes));
    // More is buffered: the players look for frames again.
    for (_, player) in shared.borrow().players.values() {
        player.poke();
    }
    let mut out: Vec<JsValue> = Vec::new();
    match result {
        Some(Ok(done)) => {
            out.push(0.into());
            out.push(done.highest_end.unwrap_or(-1.0).into());
            out.push((done.inits.len() as u32).into());
            for init in done.inits {
                out.push(init.first.into());
                out.push(init.duration.unwrap_or(-1.0).into());
                out.push((init.tracks.len() as u32).into());
                for (kind, width, height) in init.tracks {
                    out.push((if kind == TrackKind::Video { 0 } else { 1 }).into());
                    out.push(width.into());
                    out.push(height.into());
                }
            }
        }
        _ => out.push(1.into()),
    }
    Ok(JsArray::from_iter(out, context).into())
}

/// `buffered(id, ended)`: the ranges, flat.
fn buffered(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, context)?;
    let ended = args.get_or_undefined(1).to_boolean();
    let shared = shared(context)?;
    let ranges = shared.borrow_mut().buffers.get_mut(&id).map(|b| b.buffered(ended)).unwrap_or_default();
    let flat = ranges.into_iter().flat_map(|(start, end)| [JsValue::from(start), JsValue::from(end)]);
    Ok(JsArray::from_iter(flat, context).into())
}

fn remove(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, context)?;
    let start = args.get_or_undefined(1).to_number(context)?;
    let end = args.get_or_undefined(2).to_number(context)?;
    if let Some(b) = shared(context)?.borrow_mut().buffers.get_mut(&id) {
        b.remove(start, end);
    }
    Ok(JsValue::undefined())
}

fn reset(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, context)?;
    if let Some(b) = shared(context)?.borrow_mut().buffers.get_mut(&id) {
        b.reset_parser();
    }
    Ok(JsValue::undefined())
}

/// `set(id, what, value)`: 0 mode (1 is sequence), 1 timestamp offset,
/// 2 and 3 the append window's start and end.
fn set(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, context)?;
    let what = args.get_or_undefined(1).to_u32(context)?;
    let value = args.get_or_undefined(2).to_number(context)?;
    if let Some(b) = shared(context)?.borrow_mut().buffers.get_mut(&id) {
        match what {
            0 => b.set_mode(if value == 1.0 { Mode::Sequence } else { Mode::Segments }),
            1 => b.set_timestamp_offset(value),
            2 => b.window_start = value,
            _ => b.window_end = value,
        }
    }
    Ok(JsValue::undefined())
}

/// `get(id, what)`: 1 timestamp offset, 4 whether a media segment is
/// being parsed, 5 the highest end time.
fn get(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, context)?;
    let what = args.get_or_undefined(1).to_u32(context)?;
    let shared = shared(context)?;
    let mut state = shared.borrow_mut();
    let Some(b) = state.buffers.get_mut(&id) else { return Ok(0.into()) };
    Ok(match what {
        1 => b.timestamp_offset.into(),
        4 => b.parsing_media_segment().into(),
        _ => b.highest_end().into(),
    })
}

/// `player(element)`: a player for the source attached to the element.
fn player_create(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let node = crate::dom::node_id_of(args.get_or_undefined(0), context)?;
    let shared = shared(context)?;
    let mut state = shared.borrow_mut();
    state.next += 1;
    let id = state.next;
    state.players.insert(id, (node, Player::new()));
    Ok(id.into())
}

/// `sources(player, ids)`: the source buffers the player plays from.
fn player_sources(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, context)?;
    let mut ids = Vec::new();
    if let Some(list) = args.get_or_undefined(1).as_object() {
        let length = list.get(js_string!("length"), context)?.to_u32(context)?;
        for index in 0..length {
            ids.push(list.get(index, context)?.to_u32(context)?);
        }
    }
    let shared = shared(context)?;
    let state = shared.borrow();
    if let Some((_, player)) = state.players.get(&id) {
        player.set_readers(ids.iter().filter_map(|b| state.buffers.get(b)).flat_map(SourceBuffer::readers).collect());
    }
    Ok(JsValue::undefined())
}

/// `op(player, what, value)`: 0 play at, 1 pause, 2 seek to, 3 the
/// time, 4 the rate, 5 the volume, 6 drop, 7 ended (1) or not (0),
/// 8 the natural size.
fn player_op(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, context)?;
    let what = args.get_or_undefined(1).to_u32(context)?;
    let value = args.get_or_undefined(2).to_number(context)?;
    let shared = shared(context)?;
    if what == 6 {
        // Dropped outside the borrow: it joins its worker thread.
        let gone = {
            let mut state = shared.borrow_mut();
            let gone = state.players.remove(&id);
            if let Some((Some(node), _)) = &gone {
                state.updates.push(VideoUpdate::Gone(*node));
            }
            gone
        };
        drop(gone);
        return Ok(JsValue::undefined());
    }
    if what == 8 {
        // The natural size, as width * 65536 + height.
        let mut state = shared.borrow_mut();
        if let Some((Some(node), _)) = state.players.get(&id) {
            let (node, packed) = (*node, value.max(0.0) as u64);
            state.updates.push(VideoUpdate::Size(node, (packed >> 16) as u32, (packed & 0xFFFF) as u32));
        }
        return Ok(JsValue::undefined());
    }
    let state = shared.borrow();
    let Some((_, player)) = state.players.get(&id) else { return Ok(0.into()) };
    Ok(match what {
        0 => {
            player.play(value);
            JsValue::undefined()
        }
        1 => player.pause().into(),
        2 => {
            player.seek(value);
            JsValue::undefined()
        }
        3 => player.time().into(),
        4 => {
            player.set_rate(value);
            JsValue::undefined()
        }
        5 => {
            player.set_volume(value as f32);
            JsValue::undefined()
        }
        _ => {
            player.set_ended(value == 1.0);
            JsValue::undefined()
        }
    })
}

/// `file(op, ...)`: a media element's file source (`mediafile`).
/// 0 `(element, url, cors, hook)`: open the URL (`cors` 0 for no
/// `crossorigin`, 1 anonymous, 2 with credentials), `[file, player]`;
/// 1 `(file)`: close; 2 `(file, position, appetite, watch)`: drive,
/// the fetch's flags; 3 `(file)`: the buffered ranges, flat;
/// 4 `(file)`: the duration; 5 `(file)`: milliseconds since a byte came;
/// 6 `(element, blob, hook)`: open a blob, `[file, player]`;
/// 7 `(element, show)`: the element's show poster flag;
/// 8 `(element)`: what the tree noted for the element, taken;
/// 9 `(delta)`: one more (1) or one fewer (-1) element delays the
/// document's load event.
fn file_op(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let op = args.get_or_undefined(0).to_u32(context)?;
    let shared = shared(context)?;
    match op {
        0 | 6 => {
            let node = crate::dom::node_id_of(args.get_or_undefined(1), context)?;
            let (remote, local, hook) = if op == 0 {
                let text = args.get_or_undefined(2).to_string(context)?.to_std_string_escaped();
                let Ok(url) = url::Url::parse(&text) else { return Ok(JsValue::null()) };
                let (mode, credentials) = match args.get_or_undefined(3).to_u32(context)? {
                    0 => (RequestMode::NoCors, CredentialsMode::Include),
                    1 => (RequestMode::Cors, CredentialsMode::SameOrigin),
                    _ => (RequestMode::Cors, CredentialsMode::Include),
                };
                (Some((url, mode, credentials)), None, args.get_or_undefined(4).as_object())
            } else {
                let Some((bytes, _)) = args.get_or_undefined(2).as_object().and_then(|o| crate::blob::blob_contents(&o)) else { return Ok(JsValue::null()) };
                (None, Some(bytes), args.get_or_undefined(3).as_object())
            };
            let Some(hook) = hook else { return Ok(JsValue::null()) };
            let mut state = shared.borrow_mut();
            state.next += 2;
            let (file, player) = (state.next - 1, state.next);
            state.players.insert(player, (node, Player::new()));
            state.files.insert(file, MediaFile::new(remote, local, player, hook));
            Ok(JsArray::from_iter([JsValue::from(file), JsValue::from(player)], context).into())
        }
        1 => {
            let id = args.get_or_undefined(1).to_u32(context)?;
            let net = crate::fetch::net(context)?;
            // The player is dropped outside the borrow: it joins its
            // worker thread.
            let gone = {
                let mut state = shared.borrow_mut();
                let state = &mut *state;
                let player = mediafile::close(&mut state.files, &mut state.requests, id, &mut net.borrow_mut());
                let gone = player.and_then(|p| state.players.remove(&p));
                if let Some((Some(node), _)) = &gone {
                    state.updates.push(VideoUpdate::Gone(*node));
                }
                gone
            };
            drop(gone);
            Ok(JsValue::undefined())
        }
        2 => {
            let id = args.get_or_undefined(1).to_u32(context)?;
            let position = args.get_or_undefined(2).to_number(context)?;
            let appetite = args.get_or_undefined(3).to_u32(context)?.min(u32::from(mediafile::APPETITE_ALL)) as u8;
            let watch = args.get_or_undefined(4).to_boolean();
            let net = crate::fetch::net(context)?;
            let mut state = shared.borrow_mut();
            mediafile::drive(state.parts(), id, if position.is_finite() { position.max(0.0) } else { 0.0 }, appetite, watch, &mut net.borrow_mut());
            Ok(state.files.get_mut(&id).map_or(8, MediaFile::flags).into())
        }
        3 => {
            let id = args.get_or_undefined(1).to_u32(context)?;
            let ranges = shared.borrow_mut().files.get_mut(&id).map(MediaFile::buffered).unwrap_or_default();
            let flat = ranges.into_iter().flat_map(|(start, end)| [JsValue::from(start), JsValue::from(end)]);
            Ok(JsArray::from_iter(flat, context).into())
        }
        4 => {
            let id = args.get_or_undefined(1).to_u32(context)?;
            Ok(shared.borrow().files.get(&id).map_or(f64::NAN, MediaFile::duration).into())
        }
        5 => {
            let id = args.get_or_undefined(1).to_u32(context)?;
            Ok(shared.borrow().files.get(&id).map_or(0.0, MediaFile::quiet_ms).into())
        }
        7 => {
            if let Some(node) = crate::dom::node_id_of(args.get_or_undefined(1), context)? {
                shared.borrow_mut().updates.push(VideoUpdate::Poster(node, args.get_or_undefined(2).to_boolean()));
            }
            Ok(JsValue::undefined())
        }
        9 => {
            let delta = args.get_or_undefined(1).to_i32(context)?;
            let mut state = shared.borrow_mut();
            state.delaying = (state.delaying + delta).max(0);
            Ok(JsValue::undefined())
        }
        10 => {
            if let Some(node) = crate::dom::node_id_of(args.get_or_undefined(1), context)? {
                let url = match args.get_or_undefined(2) {
                    v if v.is_null_or_undefined() => None,
                    v => url::Url::parse(&v.to_string(context)?.to_std_string_escaped()).ok(),
                };
                shared.borrow_mut().updates.push(VideoUpdate::PosterUrl(node, url));
            }
            Ok(JsValue::undefined())
        }
        11 => {
            if let Some(node) = crate::dom::node_id_of(args.get_or_undefined(1), context)? {
                let panel = args.get_or_undefined(2).as_object();
                let mut state = shared.borrow_mut();
                state.updates.push(VideoUpdate::Controls(node, panel.is_some()));
                match panel {
                    Some(panel) => state.controls.insert(node, panel),
                    None => state.controls.remove(&node),
                };
            }
            Ok(JsValue::undefined())
        }
        _ => {
            let Some(node) = crate::dom::node_id_of(args.get_or_undefined(1), context)? else { return Ok(0.into()) };
            let dom = crate::dom::dom(context)?;
            let bits = dom.borrow_mut().doc.take_media_note(node);
            Ok(u32::from(bits).into())
        }
    }
}

/// Register the interfaces and members; after `EventTarget`, `Event`,
/// `DOMException`, `URL`, `Blob` and `crypto`, and before `mediael`.
pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    if context.get_data::<SharedMse>().is_none() {
        context.insert_data(SharedMse::default());
    }
    let global = context.global_object();
    let mut given = vec![global.get(js_string!("DOMException"), context)?];
    let natives: [Native; 14] = [supported, create, drop_buffer, evict, append, buffered, remove, reset, set, get, player_create, player_sources, player_op, file_op];
    for native in natives {
        let function: JsObject = FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(native)).build().into();
        given.push(function.into());
    }
    let factory = context.eval(Source::from_bytes(SOURCE.as_bytes()))?;
    let Some(made) = factory.as_object().map(|f| f.call(&JsValue::undefined(), &given, context)).transpose()?.and_then(|v| v.as_object()) else {
        return Ok(());
    };
    let event_target = crate::members::interface_pair("EventTarget", context)?;
    let protos = ObjectInitializer::new(context).build();
    let construct = made
        .get(js_string!("constructors"), context)?
        .as_object()
        .map(|c| c.get(js_string!("MediaSource"), context))
        .transpose()?
        .and_then(|f| f.as_object())
        .map(|f| NativeFunction::from_copy_closure_with_captures(trampoline, f));
    let Some(construct) = construct else { return Ok(()) };
    let source = crate::window::interface_with("MediaSource", event_target.clone(), construct, context)?;
    protos.create_data_property_or_throw(js_string!("MediaSource"), source, context)?;
    for name in ["SourceBuffer", "SourceBufferList"] {
        let proto = crate::window::interface(name, event_target.clone(), context)?;
        protos.create_data_property_or_throw(JsString::from(name), proto, context)?;
    }
    if let Some(init) = made.get(js_string!("init"), context)?.as_object() {
        init.call(&JsValue::undefined(), &[protos.into()], context)?;
    }
    // The static members: `MediaSource.isTypeSupported` and the object
    // URL pair on `URL`.
    if let Some(statics) = made.get(js_string!("statics"), context)?.as_object() {
        let place = |on: &str, name: &str, context: &mut Context| -> JsResult<()> {
            let (Some(target), Some(function)) = (global.get(JsString::from(on), context)?.as_object(), statics.get(JsString::from(name), context)?.as_object()) else {
                return Ok(());
            };
            target.define_property_or_throw(
                JsString::from(name),
                boa_engine::property::PropertyDescriptor::builder().value(function).writable(true).enumerable(true).configurable(true),
                context,
            )?;
            Ok(())
        };
        place("MediaSource", "isTypeSupported", context)?;
        place("URL", "createObjectURL", context)?;
        place("URL", "revokeObjectURL", context)?;
    }
    if let Some(bridge) = made.get(js_string!("bridge"), context)?.as_object() {
        context.insert_data(Bridge(bridge));
    }
    let Some(entries) = made.get(js_string!("entries"), context)?.as_object() else { return Ok(()) };
    crate::members::install(&entries, context)
}
