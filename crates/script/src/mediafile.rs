//! A media element's resource given by URL (HTML §4.8.11.5, the
//! resource fetch algorithm, "remote" mode): fetched through the tab's
//! network in ranges as `browser_media::file::FileReader` asks for
//! them, and played by a `Player` from the track buffers the reader
//! fills. A `Blob`'s object URL is the same with the bytes at hand.
//!
//! The states and events of the element are `mediael`'s script; this is
//! what it reaches through the bridge of `mse`: the element opens a
//! file source, drives it with its playback position and how much it
//! wants loaded, and hears back (the metadata, a duration change, an
//! error, more data, the end of the file being held) through a hook.
//! The responses to a file's requests come from the tab by request id
//! and are read here; no script sees them.

use std::collections::HashMap;
use std::time::Instant;

use boa_engine::JsObject;
use browser_dom::NodeId;
use browser_media::file::{FileError, FileReader, Pushed, Want};
use browser_media::mp4::TrackKind;
use browser_media::player::Player;
use url::Url;

use crate::fetch::{CredentialsMode, NetOp, NetRequest, NetResponseHead, NetState, RedirectMode, RequestCache, RequestMode, ScriptReferrer};

/// How much of the file the element wants now.
pub(crate) const APPETITE_NONE: u8 = 0;
/// The metadata and the frame at the playback position.
pub(crate) const APPETITE_METADATA: u8 = 1;
pub(crate) const APPETITE_ALL: u8 = 2;

/// What the element hears through its hook: the first argument.
pub(crate) const NEWS_METADATA: u8 = 0;
pub(crate) const NEWS_DURATION: u8 = 1;
/// Its second argument: 0 the resource cannot be used (not fetched, or
/// not a format the engine plays), 2 the network failed after the
/// metadata, 3 the data is corrupt.
pub(crate) const NEWS_ERROR: u8 = 2;
pub(crate) const NEWS_DATA: u8 = 3;
/// The frames up to the end of the file are held (1) or no more (0).
pub(crate) const NEWS_COMPLETE: u8 = 4;

/// A bite of a blob given to the reader at a time.
const BITE: usize = 256 * 1024;
/// Requests failing in a row, with no byte between, before the element
/// is told the network failed.
const FAILURES: u8 = 3;

/// The request whose response is awaited or arriving.
#[derive(Debug)]
struct Request {
    id: u64,
    /// The offset asked for.
    offset: u64,
    /// The response's head has come.
    head: bool,
}

/// One media element's file source.
#[derive(Debug)]
pub(crate) struct MediaFile {
    reader: FileReader,
    /// Where it is fetched from, in which mode; `None` for a blob.
    remote: Option<(Url, RequestMode, CredentialsMode)>,
    /// A blob's bytes.
    local: Option<Vec<u8>>,
    pub(crate) player: u32,
    hook: JsObject,
    request: Option<Request>,
    /// The element's playback position and appetite, as it last said.
    position: f64,
    appetite: u8,
    /// The element wants to hear of every arrival of data (it waits for
    /// some).
    watch: bool,
    /// Bytes came since the element last asked.
    received: bool,
    last_bytes: Instant,
    failures: u8,
    /// What the element has to hear, in order: (what, a, b).
    news: Vec<(u8, f64, f64)>,
    complete: bool,
    /// The element was told of the metadata.
    told: bool,
    /// An error was reported: nothing more is fetched or told.
    dead: bool,
}

/// What a file source and its player need of the shared state.
pub(crate) struct Parts<'a> {
    pub(crate) files: &'a mut HashMap<u32, MediaFile>,
    pub(crate) requests: &'a mut HashMap<u64, u32>,
    pub(crate) players: &'a HashMap<u32, (Option<NodeId>, Player)>,
}

impl MediaFile {
    pub(crate) fn new(remote: Option<(Url, RequestMode, CredentialsMode)>, local: Option<Vec<u8>>, player: u32, hook: JsObject) -> Self {
        Self {
            reader: FileReader::new(),
            remote,
            local,
            player,
            hook,
            request: None,
            position: 0.0,
            appetite: APPETITE_NONE,
            watch: true,
            received: false,
            last_bytes: Instant::now(),
            failures: 0,
            news: Vec::new(),
            complete: false,
            told: false,
            dead: false,
        }
    }

    pub(crate) fn duration(&self) -> f64 {
        self.reader.duration()
    }

    pub(crate) fn buffered(&mut self) -> Vec<(f64, f64)> {
        self.reader.buffered()
    }

    /// The element's state of the fetch: bit 0 bytes came since this
    /// was last asked, bit 1 a request is under way, bit 2 the frames to
    /// the end of the file are held, bit 3 an error ended it.
    pub(crate) fn flags(&mut self) -> u32 {
        let received = std::mem::take(&mut self.received);
        u32::from(received) | u32::from(self.request.is_some()) << 1 | u32::from(self.complete) << 2 | u32::from(self.dead) << 3
    }

    /// Milliseconds since a byte last came (or the request was made).
    pub(crate) fn quiet_ms(&self) -> f64 {
        self.last_bytes.elapsed().as_secs_f64() * 1000.0
    }

    /// The video track's size, zero by zero without one.
    fn size(&self) -> (u32, u32) {
        self.reader.tracks().iter().find(|t| t.0 == TrackKind::Video).map_or((0, 0), |t| (t.2, t.3))
    }

    fn fail(&mut self, kind: u8, requests: &mut HashMap<u64, u32>, net: &mut NetState) {
        if self.dead {
            return;
        }
        self.cancel(requests, net);
        self.dead = true;
        self.news.push((NEWS_ERROR, f64::from(kind), 0.0));
    }

    /// The reader could not go on: the format is not one the engine
    /// plays while the metadata is not known, the data corrupt after.
    fn reader_failed(&mut self, _error: &FileError, requests: &mut HashMap<u64, u32>, players: &HashMap<u32, (Option<NodeId>, Player)>, net: &mut NetState) {
        // The bytes that held the metadata held the error too: the
        // element hears of the metadata first.
        if self.reader.has_metadata() && !self.told && !self.dead {
            self.note(Pushed { metadata: true, duration: false, ask: false }, players);
        }
        let kind = if self.reader.has_metadata() { 3 } else { 0 };
        self.fail(kind, requests, net);
    }

    /// Drop the request under way, if any.
    fn cancel(&mut self, requests: &mut HashMap<u64, u32>, net: &mut NetState) {
        if let Some(request) = self.request.take() {
            requests.remove(&request.id);
            net.ops.push(NetOp::Abort(request.id));
        }
        self.reader.lost();
    }

    /// What giving the reader bytes changed, for the player and the
    /// element.
    fn note(&mut self, pushed: Pushed, players: &HashMap<u32, (Option<NodeId>, Player)>) {
        let player = players.get(&self.player).map(|p| &p.1);
        if pushed.metadata {
            self.told = true;
            if let Some(player) = player {
                player.set_readers(self.reader.readers());
            }
            let (width, height) = self.size();
            self.news.push((NEWS_METADATA, f64::from(width), f64::from(height)));
        } else if pushed.duration {
            self.news.push((NEWS_DURATION, 0.0, 0.0));
        }
        if let Some(player) = player {
            player.poke();
        }
        if self.watch && self.reader.has_metadata() && !self.news.iter().any(|n| n.0 == NEWS_DATA) {
            self.news.push((NEWS_DATA, 0.0, 0.0));
        }
    }

    /// The element wants no more than is held: nothing at all, or the
    /// metadata and the frames at its position.
    fn enough(&mut self) -> bool {
        let position = self.position;
        match self.appetite {
            APPETITE_NONE => true,
            APPETITE_METADATA => self.reader.has_metadata() && self.reader.buffered().iter().any(|r| r.0 <= position + 1e-6 && position < r.1),
            _ => false,
        }
    }

    /// Ask the reader what it wants and see to it.
    fn drive(&mut self, id: u32, requests: &mut HashMap<u64, u32>, players: &HashMap<u32, (Option<NodeId>, Player)>, net: &mut NetState) {
        // A blob is given in bites until the reader has what it wants:
        // bounded, should the two ever disagree.
        for _ in 0..100_000 {
            if self.dead {
                return;
            }
            let position = self.position;
            let want = if self.enough() {
                Want::Idle
            } else {
                match self.reader.want(position) {
                    Ok(want) => want,
                    Err(e) => {
                        self.reader_failed(&e, requests, players, net);
                        return;
                    }
                }
            };
            match want {
                Want::Continue => break,
                Want::Idle => {
                    self.cancel(requests, net);
                    break;
                }
                Want::Fetch(offset) => {
                    if self.local.is_some() {
                        if let Err(e) = self.feed(offset, players) {
                            self.reader_failed(&e, requests, players, net);
                            return;
                        }
                        continue;
                    }
                    if self.request.as_ref().is_some_and(|r| !r.head && r.offset == offset) {
                        break;
                    }
                    self.cancel(requests, net);
                    let Some((url, mode, credentials)) = self.remote.clone() else { return };
                    let request = net.next_id();
                    net.ops.push(NetOp::Start(NetRequest {
                        id: request,
                        url,
                        method: "GET".to_owned(),
                        headers: vec![("Range".to_owned(), format!("bytes={offset}-"))],
                        body: None,
                        mode,
                        credentials,
                        cache: RequestCache::Default,
                        redirect: RedirectMode::Follow,
                        integrity: String::new(),
                        force_preflight: false,
                        timeout: None,
                        keepalive: false,
                        referrer: ScriptReferrer::Client,
                        referrer_policy: browser_ipc_types::ReferrerPolicy::Empty,
                        media: true,
                    }));
                    requests.insert(request, id);
                    self.request = Some(Request { id: request, offset, head: false });
                    self.last_bytes = Instant::now();
                    break;
                }
            }
        }
        let complete = self.reader.complete();
        if complete != self.complete {
            self.complete = complete;
            if let Some((_, player)) = players.get(&self.player) {
                player.set_ended(complete);
            }
            self.news.push((NEWS_COMPLETE, f64::from(u8::from(complete)), 0.0));
        }
    }

    /// Give the reader a blob's bytes from `offset` until it asks to be
    /// asked.
    fn feed(&mut self, offset: u64, players: &HashMap<u32, (Option<NodeId>, Player)>) -> Result<(), FileError> {
        let Some(bytes) = self.local.take() else { return Ok(()) };
        let out = (|| {
            let total = bytes.len();
            if offset > total as u64 || !self.reader.begin(offset, Some(total as u64), true) {
                return Err(FileError("a place outside the blob was asked for"));
            }
            self.received = true;
            let mut at = offset as usize;
            loop {
                if at >= total {
                    let pushed = self.reader.finish()?;
                    self.note(pushed, players);
                    return Ok(());
                }
                let end = (at + BITE).min(total);
                let pushed = self.reader.push(&bytes[at..end])?;
                at = end;
                self.note(pushed, players);
                if pushed.ask {
                    return Ok(());
                }
            }
        })();
        self.local = Some(bytes);
        out
    }
}

fn header<'a>(head: &'a NetResponseHead, name: &str) -> Option<&'a str> {
    head.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim())
}

/// `Content-Range: bytes first-last/length` (RFC 9110 §14.4): the first
/// byte's offset, when the range is given, and the length, when known.
fn content_range(value: &str) -> Option<(Option<u64>, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes")?.trim_start();
    let (range, length) = rest.split_once('/')?;
    let length = length.trim().parse::<u64>().ok();
    let first = match range.trim() {
        "*" => None,
        range => Some(range.split_once('-')?.0.trim().parse::<u64>().ok()?),
    };
    Some((first, length))
}

/// The element's part: its position, appetite and whether it waits for
/// data; then the reader is asked and seen to.
pub(crate) fn drive(parts: Parts<'_>, id: u32, position: f64, appetite: u8, watch: bool, net: &mut NetState) {
    let Some(file) = parts.files.get_mut(&id) else { return };
    file.position = position;
    file.appetite = appetite;
    file.watch = watch;
    file.drive(id, parts.requests, parts.players, net);
}

/// The head of the response to a file's request.
pub(crate) fn response(parts: Parts<'_>, request: u64, head: &NetResponseHead, net: &mut NetState) {
    let Some(&id) = parts.requests.get(&request) else { return };
    let Some(file) = parts.files.get_mut(&id) else { return };
    let Some(asked) = file.request.as_mut().filter(|r| r.id == request) else { return };
    asked.head = true;
    let offset = asked.offset;
    file.last_bytes = Instant::now();
    // A body with a content coding is not the file's own bytes: its
    // length is not the file's, and a range of it means nothing.
    let coded = header(head, "content-encoding").is_some_and(|v| !v.is_empty() && !v.eq_ignore_ascii_case("identity"));
    let began = match head.status {
        206 => match header(head, "content-range").and_then(content_range) {
            Some((Some(first), length)) => file.reader.begin(first, length, true),
            _ => false,
        },
        200 => {
            let length = header(head, "content-length").and_then(|v| v.parse::<u64>().ok()).filter(|_| !coded);
            // The whole file came: a server that says it takes ranges
            // is believed when it was asked for the file from its start.
            let ranges = offset == 0 && !coded && header(head, "accept-ranges").is_some_and(|v| v.eq_ignore_ascii_case("bytes"));
            file.reader.begin(0, length, ranges)
        }
        // The range starts at or after the end of the file.
        416 => {
            let length = header(head, "content-range").and_then(content_range).and_then(|r| r.1);
            let began = file.reader.begin(offset, length.or(Some(offset)), true);
            if began {
                match file.reader.finish() {
                    Ok(pushed) => file.note(pushed, parts.players),
                    Err(e) => {
                        file.reader_failed(&e, parts.requests, parts.players, net);
                        return;
                    }
                }
                file.cancel(parts.requests, net);
                file.drive(id, parts.requests, parts.players, net);
                return;
            }
            false
        }
        _ => false,
    };
    if !began {
        failed(parts, request, net);
    }
}

/// More of the body of the response to a file's request. True when the
/// element has something to hear.
pub(crate) fn data(parts: Parts<'_>, request: u64, bytes: &[u8], net: &mut NetState) -> bool {
    let Some(&id) = parts.requests.get(&request) else { return false };
    let Some(file) = parts.files.get_mut(&id) else { return false };
    if file.request.as_ref().is_none_or(|r| r.id != request || !r.head) {
        return false;
    }
    file.failures = 0;
    file.received = true;
    file.last_bytes = Instant::now();
    match file.reader.push(bytes) {
        Ok(pushed) => {
            file.note(pushed, parts.players);
            // The reader wants something else, or the element has all
            // it wants (`preload=metadata`): the request stops here.
            if pushed.ask || (file.appetite != APPETITE_ALL && file.enough()) {
                file.drive(id, parts.requests, parts.players, net);
            }
        }
        Err(e) => file.reader_failed(&e, parts.requests, parts.players, net),
    }
    !file.news.is_empty()
}

/// The body of the response to a file's request ended.
pub(crate) fn done(parts: Parts<'_>, request: u64, net: &mut NetState) {
    let Some(id) = parts.requests.remove(&request) else { return };
    let Some(file) = parts.files.get_mut(&id) else { return };
    if file.request.as_ref().is_none_or(|r| r.id != request) {
        return;
    }
    file.request = None;
    match file.reader.finish() {
        Ok(pushed) => {
            file.note(pushed, parts.players);
            file.drive(id, parts.requests, parts.players, net);
        }
        Err(e) => file.reader_failed(&e, parts.requests, parts.players, net),
    }
}

/// A file's request failed: before anything of the file is known the
/// resource cannot be used; after, what is missing is asked for again,
/// a few times.
pub(crate) fn failed(parts: Parts<'_>, request: u64, net: &mut NetState) {
    let Some(id) = parts.requests.remove(&request) else { return };
    let Some(file) = parts.files.get_mut(&id) else { return };
    if file.request.as_ref().is_none_or(|r| r.id != request) {
        return;
    }
    // The tab may still hold the request (a response refused here).
    net.ops.push(NetOp::Abort(request));
    file.request = None;
    file.reader.lost();
    if !file.reader.has_metadata() {
        file.fail(0, parts.requests, net);
        return;
    }
    file.failures += 1;
    if file.failures >= FAILURES {
        file.fail(2, parts.requests, net);
    } else {
        file.drive(id, parts.requests, parts.players, net);
    }
}

/// Close a file source: its request is dropped. Its player is the
/// caller's to drop.
pub(crate) fn close(files: &mut HashMap<u32, MediaFile>, requests: &mut HashMap<u64, u32>, id: u32, net: &mut NetState) -> Option<u32> {
    let mut file = files.remove(&id)?;
    file.cancel(requests, net);
    Some(file.player)
}

/// What the elements have to hear, taken: each with its hook.
pub(crate) fn take_news(files: &mut HashMap<u32, MediaFile>) -> Vec<(JsObject, u8, f64, f64)> {
    let mut out = Vec::new();
    let mut ids: Vec<u32> = files.keys().copied().collect();
    ids.sort_unstable();
    for id in ids {
        if let Some(file) = files.get_mut(&id) {
            for (what, a, b) in std::mem::take(&mut file.news) {
                out.push((file.hook.clone(), what, a, b));
            }
        }
    }
    out
}

/// True when an element has something to hear.
pub(crate) fn has_news(files: &HashMap<u32, MediaFile>) -> bool {
    files.values().any(|f| !f.news.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_values() {
        assert_eq!(content_range("bytes 0-99/1000"), Some((Some(0), Some(1000))));
        assert_eq!(content_range("bytes 500-999/*"), Some((Some(500), None)));
        assert_eq!(content_range("bytes */1000"), Some((None, Some(1000))));
        assert_eq!(content_range(" bytes  7-9 / 10 "), Some((Some(7), Some(10))));
        assert_eq!(content_range("items 0-9/10"), None);
        assert_eq!(content_range("bytes x-9/10"), None);
    }
}
