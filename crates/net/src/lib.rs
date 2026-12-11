//! Network layer: the only code in the browser that opens sockets.
//!
//! An HTTP client on hyper with rustls and the pure-Rust crypto provider.
//! Requests run on a tokio runtime owned by `NetService`; results stream
//! back to the caller through a sink closure as `NetToTab` messages.
//!
//! Scope: GET, redirects, gzip/deflate/br, timeouts, `data:` URLs, a
//! cookie jar and an in-memory HTTP cache shared by every tab. The ad
//! filter comes in Phase 4.

#![forbid(unsafe_code)]

mod cache;
mod cookies;
mod decode;

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use browser_ipc_types::{NetToTab, ReferrerPolicy, RequestId};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Uri, header};
use http_body_util::{BodyExt, Full};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use url::Url;

pub use cache::{CacheMode, CachedResponse, HttpCache, Lookup, Timing};
pub use cookies::{CookieJar, SameSite, StoredCookie};
use decode::Decoder;

/// The user agent string sent with every request.
/// The `User-Agent` sent and reported (`navigator.userAgent`): Chrome's
/// frozen format for the platform, as every Chromium-family browser
/// (Edge, Brave, Opera) presents itself, because sites serve unknown
/// agents degraded or blocked pages (Stack Overflow's front answers 403
/// to a bare token; see the live test). The major version is a fixed
/// token to bump with releases.
#[cfg(target_os = "windows")]
pub const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";
#[cfg(target_os = "macos")]
pub const USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub const USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";

/// Redirects followed before giving up.
const MAX_REDIRECTS: usize = 20;
/// Time allowed for the response headers, and between body chunks.
const TIMEOUT: Duration = Duration::from_secs(30);
/// Bodies larger than this are cut off.
const MAX_BODY: usize = 256 * 1024 * 1024;

type HttpsClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// A request from a tab.
#[derive(Debug, Clone)]
pub struct FetchRequest {
    pub url: Url,
    pub method: Method,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub cache: CacheMode,
    /// Whether cookies go with the request and are taken from its
    /// responses (Fetch's credentials mode).
    pub credentials: Credentials,
    /// Whether redirects are followed here or handed back.
    pub redirect: Redirect,
    /// Where the `Referer` comes from, and the policy (Fetch's request
    /// referrer and referrer policy); none for no referrer. Each hop
    /// determines it again from what the last one determined, under the
    /// policy a redirect may change (`Referrer-Policy` on the redirect).
    pub referrer: Option<browser_ipc_types::RequestReferrer>,
    /// A media resource: its body is handed on as it comes however long
    /// it is (no size limit) and is not kept for the cache; whoever asked
    /// cancels it when it has enough (`FetchControl::cancel`).
    pub streaming: bool,
}

/// A request under way, for whoever started it: it can be cancelled.
/// Dropping this does not cancel the request.
#[derive(Debug, Clone, Default)]
pub struct FetchControl(Option<tokio::task::AbortHandle>);

impl FetchControl {
    /// Stop the request: its connection (or stream) is given up and
    /// nothing more is reported for it.
    pub fn cancel(&self) {
        if let Some(handle) = &self.0 {
            handle.abort();
        }
    }
}

/// What a redirect response does: followed (up to the limit), or
/// delivered as the response it is, for a caller that follows redirects
/// itself (a script's `fetch`, whose every hop has checks of its own).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Redirect {
    #[default]
    Follow,
    Manual,
}

/// Fetch's credentials mode: cookies on every hop, only on hops to the
/// given origin (`same-origin`, what a CORS-mode font or `fetch()` uses
/// by default), or never.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Credentials {
    #[default]
    Include,
    SameOrigin(url::Origin),
    Omit,
}

impl Credentials {
    /// Whether a hop to `url` carries (and stores) cookies.
    pub fn allows(&self, url: &Url) -> bool {
        match self {
            Credentials::Include => true,
            Credentials::SameOrigin(origin) => url.origin() == *origin,
            Credentials::Omit => false,
        }
    }
}

impl FetchRequest {
    pub fn get(url: Url) -> Self {
        Self {
            url,
            method: Method::GET,
            headers: Vec::new(),
            body: None,
            cache: CacheMode::Default,
            credentials: Credentials::Include,
            redirect: Redirect::Follow,
            referrer: None,
            streaming: false,
        }
    }
}

/// Fetch's main fetch, step 9: the request's referrer determined for
/// the hop to `url`, which becomes the request's referrer from then on
/// (a later hop starts from it, not from the page).
fn determine_referrer(
    referrer: &mut Option<browser_ipc_types::RequestReferrer>,
    url: &Url,
) -> Option<Url> {
    let r = referrer.as_mut()?;
    match browser_ipc_types::referrer::determine(&r.source, r.policy, url) {
        Some(u) => {
            r.source = u.clone();
            Some(u)
        }
        None => {
            *referrer = None;
            None
        }
    }
}

/// Where response events go. Called from runtime threads.
pub type Sink = Arc<dyn Fn(NetToTab) + Send + Sync>;

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("runtime: {0}")]
    Runtime(#[from] std::io::Error),
    #[error("tls: {0}")]
    Tls(#[from] rustls::Error),
}

/// State every request consults: the cookie jar and the cache. Shared by
/// all tabs, since one browser has one jar (a login in one tab holds in
/// the next) and one cache.
#[derive(Debug, Default)]
struct Shared {
    cookies: Mutex<CookieJar>,
    cache: Mutex<HttpCache>,
}

impl Shared {
    fn cookies(&self) -> MutexGuard<'_, CookieJar> {
        self.cookies.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cache(&self) -> MutexGuard<'_, HttpCache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Owns the runtime and the HTTP client. One per browser.
pub struct NetService {
    runtime: tokio::runtime::Runtime,
    client: HttpsClient,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for NetService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NetService")
    }
}

impl NetService {
    pub fn new() -> Result<Self, NetError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("net")
            .enable_all()
            .build()?;

        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let provider = Arc::new(rustls_rustcrypto::provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();

        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .enable_http2()
            .build();

        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(60))
            .build(https);

        Ok(Self {
            runtime,
            client,
            shared: Arc::new(Shared::default()),
        })
    }

    /// The browser's cookie jar. Hold the guard briefly; requests on the
    /// runtime threads wait on it.
    pub fn cookies(&self) -> MutexGuard<'_, CookieJar> {
        self.shared.cookies()
    }

    /// The in-memory HTTP cache.
    pub fn cache(&self) -> MutexGuard<'_, HttpCache> {
        self.shared.cache()
    }

    /// Start a request. Events arrive on `sink` from a runtime thread until
    /// `ResponseEnd` or `Failed`.
    pub fn fetch(&self, id: RequestId, request: FetchRequest, sink: Sink) -> FetchControl {
        if request.url.scheme() == "data" {
            let mut referrer = request.referrer.clone();
            let referrer = determine_referrer(&mut referrer, &request.url);
            fetch_data_url(id, &request.url, referrer, &sink);
            return FetchControl(None);
        }
        let client = self.client.clone();
        let shared = self.shared.clone();
        let task = self.runtime.spawn(async move {
            if let Err(e) = run(client, shared, id, request, &sink).await {
                sink(NetToTab::Failed {
                    id,
                    error: e.to_string(),
                });
            }
        });
        FetchControl(Some(task.abort_handle()))
    }
}

#[derive(Debug, thiserror::Error)]
enum FetchError {
    #[error("unsupported scheme {0}")]
    Scheme(String),
    #[error("invalid url")]
    Url,
    #[error("too many redirects")]
    Redirects,
    #[error("timed out")]
    Timeout,
    #[error("{0}")]
    Http(#[from] hyper_util::client::legacy::Error),
    #[error("body: {0}")]
    Body(#[from] hyper::Error),
    #[error("response too large")]
    TooLarge,
    #[error("decompression failed: {0}")]
    Decode(std::io::Error),
    #[error("not in the cache")]
    NotCached,
}

/// The reason phrase of a response's status line: what the server sent
/// over HTTP/1 (hyper keeps it only when it is not the canonical one),
/// nothing over HTTP/2 and later.
fn reason_phrase<B>(response: &hyper::Response<B>) -> String {
    if response.version() >= http::Version::HTTP_2 {
        return String::new();
    }
    match response.extensions().get::<hyper::ext::ReasonPhrase>() {
        Some(reason) => String::from_utf8_lossy(reason.as_bytes()).into_owned(),
        None => response.status().canonical_reason().unwrap_or("").to_owned(),
    }
}

async fn run(
    client: HttpsClient,
    shared: Arc<Shared>,
    id: RequestId,
    request: FetchRequest,
    sink: &Sink,
) -> Result<(), FetchError> {
    let mut url = request.url.clone();
    let mut method = request.method.clone();
    let mut body = request.body.clone();
    let mut mode = request.cache;
    // A redirect made the request a GET: its body's headers go (Fetch's
    // HTTP-redirect fetch, the request-body-header names), and so does
    // `Origin`, which a GET navigation does not send.
    let mut made_get = false;
    let mut referrer = request.referrer.clone();

    for _ in 0..=MAX_REDIRECTS {
        match url.scheme() {
            "http" | "https" => {}
            other => return Err(FetchError::Scheme(other.to_owned())),
        }
        let uri: Uri = url.as_str().parse().map_err(|_| FetchError::Url)?;
        let hop_referrer = determine_referrer(&mut referrer, &url);

        let mut headers = HeaderMap::new();
        headers.insert(header::USER_AGENT, HeaderValue::from_static(USER_AGENT));
        headers.insert(
            header::ACCEPT,
            // What this browser decodes, and no more: a server that is
            // told `image/avif` builds its pages with AVIF images, which
            // are not decoded here (plan/03-crates.md).
            HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,image/webp,image/apng,*/*;q=0.8"),
        );
        headers.insert(header::ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));
        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip, deflate, br"));
        for (k, v) in &request.headers {
            if made_get
                && matches!(
                    k.to_ascii_lowercase().as_str(),
                    "content-encoding" | "content-language" | "content-location" | "content-type" | "origin"
                )
            {
                continue;
            }
            // A value is a byte string: a script's header may carry code
            // points up to U+00FF, one byte each (Fetch's isomorphic
            // encoding); anything else is sent as its UTF-8.
            let bytes: Vec<u8> = if v.chars().all(|c| (c as u32) <= 0xFF) {
                v.chars().map(|c| c as u8).collect()
            } else {
                v.as_bytes().to_vec()
            };
            if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_bytes(&bytes)) {
                headers.insert(name, value);
            }
        }
        // Fetch's HTTP-network-or-cache fetch, step 11: a referrer that is
        // a URL goes as `Referer`, serialized.
        if let Some(r) = &hop_referrer
            && let Ok(value) = HeaderValue::from_str(r.as_str())
        {
            headers.insert(header::REFERER, value);
        }
        let credentials = request.credentials.allows(&url);
        if credentials
            && let Some(cookie) = shared.cookies().cookie_header(&url, SystemTime::now())
            && let Ok(value) = HeaderValue::from_str(&cookie)
        {
            headers.insert(header::COOKIE, value);
        }
        let request_headers = header_list(&headers);

        // Only GET responses are cached.
        let key = HttpCache::key(&url);
        let mut conditional = false;
        if method == Method::GET {
            match shared.cache().lookup(&key, &request_headers, mode, Instant::now()) {
                Lookup::Fresh(cached) => {
                    serve_cached(id, &url, cached, hop_referrer.clone(), sink);
                    return Ok(());
                }
                Lookup::Stale { etag, last_modified } => {
                    if let Some(v) = etag.and_then(|e| HeaderValue::from_str(&e).ok()) {
                        headers.insert(header::IF_NONE_MATCH, v);
                        conditional = true;
                    }
                    if let Some(v) = last_modified.and_then(|m| HeaderValue::from_str(&m).ok()) {
                        headers.insert(header::IF_MODIFIED_SINCE, v);
                        conditional = true;
                    }
                }
                Lookup::Miss => {}
            }
        }
        if mode == CacheMode::OnlyIfCached {
            return Err(FetchError::NotCached);
        }

        let mut req = Request::builder()
            .method(method.clone())
            .uri(uri)
            .body(Full::new(Bytes::from(body.clone().unwrap_or_default())))
            .map_err(|_| FetchError::Url)?;
        *req.headers_mut() = headers;

        let request_time = Instant::now();
        let response = tokio::time::timeout(TIMEOUT, client.request(req))
            .await
            .map_err(|_| FetchError::Timeout)??;
        let timing = Timing {
            request: request_time,
            response: Instant::now(),
            wall: SystemTime::now(),
        };
        let status = response.status();

        // Every hop may set cookies, redirects and 304s included (not when
        // the request goes without credentials).
        if credentials {
            let mut jar = shared.cookies();
            for value in response.headers().get_all(header::SET_COOKIE) {
                jar.store(&url, &String::from_utf8_lossy(value.as_bytes()), timing.wall);
            }
        }

        if status == StatusCode::NOT_MODIFIED && conditional {
            let head = header_list(response.headers());
            if let Some(cached) = shared.cache().revalidated(&key, &head, timing) {
                serve_cached(id, &url, cached, hop_referrer.clone(), sink);
                return Ok(());
            }
            // The entry went away between lookup and answer: fetch it plain.
            mode = CacheMode::Reload;
            continue;
        }

        if request.redirect == Redirect::Follow
            && status.is_redirection()
            && let Some(location) = response.headers().get(header::LOCATION)
            && let Ok(location) = location.to_str()
            && let Ok(next) = url.join(location)
        {
            // 303 always becomes GET; 301/302 do for POST, per browsers.
            if status == StatusCode::SEE_OTHER
                || ((status == StatusCode::MOVED_PERMANENTLY || status == StatusCode::FOUND) && method == Method::POST)
            {
                made_get |= method != Method::GET;
                method = Method::GET;
                body = None;
            }
            // Fetch's HTTP-redirect fetch, step 19: the redirect's own
            // `Referrer-Policy` becomes the request's policy.
            let policy = ReferrerPolicy::from_headers(
                response.headers().iter().filter_map(|(k, v)| Some((k.as_str(), v.to_str().ok()?))),
            );
            if policy != ReferrerPolicy::Empty
                && let Some(r) = &mut referrer
            {
                r.policy = policy;
            }
            url = next;
            continue;
        }

        let headers = header_list(response.headers());
        // A redirect handed back to the caller is not stored: an entry
        // for it would be served as the final response to a request that
        // follows redirects here.
        let handed_back = request.redirect == Redirect::Manual && status.is_redirection();
        let policy = if method == Method::GET && mode != CacheMode::NoStore && !handed_back && !request.streaming {
            shared.cache().policy(status.as_u16(), &headers, &request_headers, timing)
        } else {
            None
        };
        let max_entry = shared.cache().max_entry();
        let mut decoder = Decoder::for_encoding(
            response
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok())
                .unwrap_or(""),
        );
        let status_text = reason_phrase(&response);
        sink(NetToTab::ResponseStart {
            id,
            status: status.as_u16(),
            status_text: status_text.clone(),
            headers: headers.clone(),
            final_url: url.clone(),
            referrer: hop_referrer.clone().map(Box::new),
        });

        // A copy of the decoded body is kept for the cache while it stays
        // under the entry limit.
        let mut copy: Option<Vec<u8>> = policy.as_ref().map(|_| Vec::new());
        let mut body_stream = response.into_body();
        let mut total = 0usize;
        loop {
            let frame = tokio::time::timeout(TIMEOUT, body_stream.frame())
                .await
                .map_err(|_| FetchError::Timeout)?;
            let Some(frame) = frame else { break };
            let frame = frame?;
            let Ok(data) = frame.into_data() else { continue };
            total += data.len();
            if total > MAX_BODY && !request.streaming {
                return Err(FetchError::TooLarge);
            }
            let out = decoder.push(&data).map_err(FetchError::Decode)?;
            if !out.is_empty() {
                keep_copy(&mut copy, &out, max_entry);
                sink(NetToTab::ResponseChunk { id, bytes: out });
            }
        }
        let out = decoder.finish().map_err(FetchError::Decode)?;
        if !out.is_empty() {
            keep_copy(&mut copy, &out, max_entry);
            sink(NetToTab::ResponseChunk { id, bytes: out });
        }
        sink(NetToTab::ResponseEnd { id });
        if let (Some(policy), Some(copy)) = (policy, copy) {
            let mut cache = shared.cache();
            cache.store(key.clone(), status.as_u16(), headers, Bytes::from(copy), policy, timing);
            cache.set_status_text(&key, status_text);
        }
        return Ok(());
    }
    Err(FetchError::Redirects)
}

fn keep_copy(copy: &mut Option<Vec<u8>>, out: &[u8], max_entry: usize) {
    if let Some(buf) = copy {
        if buf.len() + out.len() > max_entry {
            *copy = None;
        } else {
            buf.extend_from_slice(out);
        }
    }
}

/// Deliver a cached response as if it had just arrived.
fn serve_cached(id: RequestId, url: &Url, cached: CachedResponse, referrer: Option<Url>, sink: &Sink) {
    let mut headers = cached.headers;
    headers.push(("age".to_owned(), cached.age.to_string()));
    sink(NetToTab::ResponseStart {
        id,
        status: cached.status,
        status_text: cached.status_text,
        headers,
        final_url: url.clone(),
        referrer: referrer.map(Box::new),
    });
    if !cached.body.is_empty() {
        sink(NetToTab::ResponseChunk {
            id,
            bytes: cached.body.to_vec(),
        });
    }
    sink(NetToTab::ResponseEnd { id });
}

/// A header map as (name, value) strings, each value byte as the code
/// point of that number (Fetch's isomorphic decode): nothing is lost, and
/// `headers.get()` gives scripts the bytes as browsers do.
fn header_list(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(k, v)| (k.as_str().to_owned(), v.as_bytes().iter().map(|&b| char::from(b)).collect()))
        .collect()
}

/// `data:` URLs are answered synchronously from the caller's thread.
fn fetch_data_url(id: RequestId, url: &Url, referrer: Option<Url>, sink: &Sink) {
    let parsed = data_url::DataUrl::process(url.as_str());
    let (bytes, mime) = match parsed.and_then(|d| {
        let mime = d.mime_type().to_string();
        d.decode_to_vec().map(|(b, _)| (b, mime)).map_err(|_| data_url::DataUrlError::NotADataUrl)
    }) {
        Ok(v) => v,
        Err(_) => {
            sink(NetToTab::Failed {
                id,
                error: "invalid data: URL".to_owned(),
            });
            return;
        }
    };
    sink(NetToTab::ResponseStart {
        id,
        status: 200,
        status_text: "OK".to_owned(),
        headers: vec![("content-type".to_owned(), mime)],
        final_url: url.clone(),
        referrer: referrer.map(Box::new),
    });
    sink(NetToTab::ResponseChunk { id, bytes });
    sink(NetToTab::ResponseEnd { id });
}

/// Content type helpers used by tabs.
pub fn content_type(headers: &[(String, String)]) -> Option<mime::Mime> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .and_then(|(_, v)| v.parse::<mime::Mime>().ok())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, channel};

    #[test]
    fn data_url_round_trip() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let e2 = events.clone();
        let sink: Sink = Arc::new(move |ev| e2.lock().unwrap().push(ev));
        let url = Url::parse("data:text/plain;base64,aGVsbG8=").unwrap();
        fetch_data_url(RequestId(1), &url, None, &sink);
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 3);
        match &events[1] {
            NetToTab::ResponseChunk { bytes, .. } => assert_eq!(bytes, b"hello"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn service_constructs() {
        // Builds the TLS config with the pure-Rust provider and the runtime.
        let svc = NetService::new().expect("net service");
        drop(svc);
    }

    // ----- loopback server -----

    /// A one-connection-at-a-time HTTP/1.1 responder on 127.0.0.1 that
    /// records each request head and answers with the next canned
    /// response. Not the internet: nothing leaves the machine.
    struct Server {
        base: Url,
        heads: Arc<Mutex<Vec<String>>>,
    }

    impl Server {
        fn start(responses: Vec<String>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let heads = Arc::new(Mutex::new(Vec::new()));
            let recorded = heads.clone();
            std::thread::spawn(move || {
                for response in responses {
                    let Ok((mut stream, _)) = listener.accept() else { return };
                    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        let Ok(n) = stream.read(&mut buf) else { break };
                        if n == 0 {
                            break;
                        }
                        head.extend_from_slice(&buf[..n]);
                    }
                    recorded
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&head).to_ascii_lowercase());
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });
            Self {
                base: Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap(),
                heads,
            }
        }

        fn url(&self, path: &str) -> Url {
            self.base.join(path).unwrap()
        }

        fn heads(&self) -> Vec<String> {
            self.heads.lock().unwrap().clone()
        }
    }

    fn response(status: &str, extra_headers: &[&str], body: &str) -> String {
        let mut s = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
        for h in extra_headers {
            s.push_str(h);
            s.push_str("\r\n");
        }
        s.push_str("\r\n");
        s.push_str(body);
        s
    }

    struct Fetched {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    fn fetch(svc: &NetService, request: FetchRequest) -> Result<Fetched, String> {
        let (tx, rx): (_, Receiver<NetToTab>) = channel();
        let sink: Sink = Arc::new(move |ev| {
            let _ = tx.send(ev);
        });
        svc.fetch(RequestId(1), request, sink);
        let mut out = Fetched {
            status: 0,
            headers: Vec::new(),
            body: Vec::new(),
        };
        loop {
            match rx.recv_timeout(Duration::from_secs(10)).expect("net answered") {
                NetToTab::ResponseStart { status, headers, .. } => {
                    out.status = status;
                    out.headers = headers;
                }
                NetToTab::ResponseChunk { bytes, .. } => out.body.extend(bytes),
                NetToTab::ResponseEnd { .. } => return Ok(out),
                NetToTab::Failed { error, .. } => return Err(error),
            }
        }
    }

    fn has_header(headers: &[(String, String)], name: &str) -> bool {
        headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
    }

    /// Real hosts over TLS with the pure-Rust provider: the handshake,
    /// the cipher suites they pick, compressed bodies, redirects and
    /// cookies. Needs the network: `cargo test -p browser-net -- --ignored`.
    #[test]
    #[ignore]
    fn live_sites_load_over_tls_with_compression_redirects_and_cookies() {
        let svc = NetService::new().unwrap();
        let sites = [
            "https://www.google.com/",
            "https://www.youtube.com/",
            "https://www.wikipedia.org/",
            "https://github.com/",
            "https://www.bbc.com/",
            "https://www.cloudflare.com/",
            "https://www.iana.org/",
            "https://www.amazon.com/",
            "https://www.reddit.com/",
            "https://stackoverflow.com/",
        ];
        let mut failures = Vec::new();
        for site in sites {
            let request = FetchRequest::get(Url::parse(site).unwrap());
            match fetch_live(&svc, request) {
                Ok(f) => {
                    let text = String::from_utf8_lossy(&f.body).to_ascii_lowercase();
                    let encoding = f.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-encoding")).map(|(_, v)| v.clone());
                    eprintln!("{site}: {} {} bytes, encoding {encoding:?}", f.status, f.body.len());
                    if f.status >= 400 || !text.contains("<html") {
                        failures.push(format!("{site}: status {} body {} bytes without <html", f.status, f.body.len()));
                    }
                }
                Err(e) => failures.push(format!("{site}: {e}")),
            }
        }
        // Plain http redirects to https and is followed.
        match fetch_live(&svc, FetchRequest::get(Url::parse("http://github.com/").unwrap())) {
            Ok(f) if f.status == 200 => {}
            Ok(f) => failures.push(format!("http://github.com/: status {}", f.status)),
            Err(e) => failures.push(format!("http://github.com/: {e}")),
        }
        assert!(!svc.cookies().is_empty(), "the sites set cookies");
        assert!(failures.is_empty(), "live failures:\n{}", failures.join("\n"));
    }

    fn fetch_live(svc: &NetService, request: FetchRequest) -> Result<Fetched, String> {
        let (tx, rx): (_, Receiver<NetToTab>) = channel();
        let sink: Sink = Arc::new(move |ev| {
            let _ = tx.send(ev);
        });
        svc.fetch(RequestId(1), request, sink);
        let mut out = Fetched {
            status: 0,
            headers: Vec::new(),
            body: Vec::new(),
        };
        loop {
            match rx.recv_timeout(Duration::from_secs(40)).map_err(|_| "no answer in 40 s".to_owned())? {
                NetToTab::ResponseStart { status, headers, .. } => {
                    out.status = status;
                    out.headers = headers;
                }
                NetToTab::ResponseChunk { bytes, .. } => out.body.extend(bytes),
                NetToTab::ResponseEnd { .. } => return Ok(out),
                NetToTab::Failed { error, .. } => return Err(error),
            }
        }
    }

    #[test]
    fn cookie_set_by_one_response_is_sent_with_the_next_request() {
        let server = Server::start(vec![
            response("200 OK", &["Set-Cookie: sid=abc; Path=/", "Set-Cookie: other=1; Path=/private"], "one"),
            response("200 OK", &[], "two"),
        ]);
        let svc = NetService::new().unwrap();
        let a = fetch(&svc, FetchRequest::get(server.url("/a"))).unwrap();
        assert_eq!(a.body, b"one");
        let b = fetch(&svc, FetchRequest::get(server.url("/b"))).unwrap();
        assert_eq!(b.body, b"two");
        let heads = server.heads();
        assert_eq!(heads.len(), 2);
        assert!(!heads[0].contains("cookie:"));
        assert!(heads[1].contains("cookie: sid=abc\r\n"), "{}", heads[1]);
        assert_eq!(svc.cookies().len(), 2);
    }

    #[test]
    fn header_values_are_decoded_byte_for_byte() {
        // "é" is sent as its two UTF-8 bytes: each becomes one code point.
        let server = Server::start(vec![response("200 OK", &["X-Name: é"], "b")]);
        let svc = NetService::new().unwrap();
        let got = fetch(&svc, FetchRequest::get(server.url("/"))).unwrap();
        let value = got.headers.iter().find(|(k, _)| k == "x-name").map(|(_, v)| v.clone());
        assert_eq!(value.as_deref(), Some("\u{c3}\u{a9}"));
    }

    #[test]
    fn the_referer_is_determined_per_hop_and_a_redirect_sets_the_policy() {
        let b = Server::start(vec![response("200 OK", &[], "b"), response("200 OK", &[], "c")]);
        let location = format!("Location: {}", b.url("/next"));
        let a = Server::start(vec![response("302 Found", &[&location, "Referrer-Policy: bogus, origin"], "")]);
        let svc = NetService::new().unwrap();
        let mut request = FetchRequest::get(a.url("/start"));
        request.referrer = Some(browser_ipc_types::RequestReferrer {
            source: Url::parse("http://u:p@127.0.0.1:9/page?q=1#frag").unwrap(),
            policy: ReferrerPolicy::UnsafeUrl,
        });
        assert_eq!(fetch(&svc, request).unwrap().body, b"b");
        // The first hop: the whole URL, stripped; the second, under the
        // redirect's `origin`.
        assert!(a.heads()[0].contains("referer: http://127.0.0.1:9/page?q=1\r\n"), "{}", a.heads()[0]);
        assert!(b.heads()[0].contains("referer: http://127.0.0.1:9/\r\n"), "{}", b.heads()[0]);
        // No referrer, no header.
        assert_eq!(fetch(&svc, FetchRequest::get(b.url("/plain"))).unwrap().body, b"c");
        assert!(!b.heads()[1].contains("referer:"), "{}", b.heads()[1]);
    }

    #[test]
    fn cookie_set_on_a_redirect_reaches_the_next_hop() {
        let server = Server::start(vec![
            response("302 Found", &["Location: /landing", "Set-Cookie: hop=1"], ""),
            response("200 OK", &[], "landed"),
        ]);
        let svc = NetService::new().unwrap();
        let r = fetch(&svc, FetchRequest::get(server.url("/start"))).unwrap();
        assert_eq!(r.body, b"landed");
        let heads = server.heads();
        assert!(heads[1].starts_with("get /landing "));
        assert!(heads[1].contains("cookie: hop=1\r\n"), "{}", heads[1]);
    }

    #[test]
    fn fresh_response_is_served_from_cache_without_a_request() {
        let server = Server::start(vec![
            response("200 OK", &["Cache-Control: max-age=60", "Content-Type: text/plain"], "cached"),
            response("200 OK", &[], "should not be asked"),
        ]);
        let svc = NetService::new().unwrap();
        let first = fetch(&svc, FetchRequest::get(server.url("/page"))).unwrap();
        assert_eq!(first.body, b"cached");
        assert!(!has_header(&first.headers, "age"));
        let second = fetch(&svc, FetchRequest::get(server.url("/page#frag"))).unwrap();
        assert_eq!(second.status, 200);
        assert_eq!(second.body, b"cached");
        assert!(has_header(&second.headers, "age"));
        assert!(has_header(&second.headers, "content-type"));
        assert_eq!(server.heads().len(), 1);
        assert_eq!(svc.cache().len(), 1);
    }

    #[test]
    fn stale_entry_is_revalidated_and_a_304_serves_the_stored_body() {
        let server = Server::start(vec![
            response("200 OK", &["Cache-Control: no-cache", "ETag: \"v1\""], "stored"),
            response("304 Not Modified", &["ETag: \"v1\"", "Cache-Control: max-age=60"], ""),
            response("200 OK", &[], "unreachable"),
        ]);
        let svc = NetService::new().unwrap();
        fetch(&svc, FetchRequest::get(server.url("/doc"))).unwrap();
        let second = fetch(&svc, FetchRequest::get(server.url("/doc"))).unwrap();
        assert_eq!(second.status, 200);
        assert_eq!(second.body, b"stored");
        let heads = server.heads();
        assert_eq!(heads.len(), 2);
        assert!(heads[1].contains("if-none-match: \"v1\"\r\n"), "{}", heads[1]);
        // The 304 made it fresh: no third request.
        let third = fetch(&svc, FetchRequest::get(server.url("/doc"))).unwrap();
        assert_eq!(third.body, b"stored");
        assert_eq!(server.heads().len(), 2);
    }

    #[test]
    fn reload_bypasses_the_cache_and_replaces_the_entry() {
        let server = Server::start(vec![
            response("200 OK", &["Cache-Control: max-age=60"], "one"),
            response("200 OK", &["Cache-Control: max-age=60"], "two"),
        ]);
        let svc = NetService::new().unwrap();
        fetch(&svc, FetchRequest::get(server.url("/r"))).unwrap();
        let mut reload = FetchRequest::get(server.url("/r"));
        reload.cache = CacheMode::Reload;
        assert_eq!(fetch(&svc, reload).unwrap().body, b"two");
        // Now cached: the plain fetch sees "two" without a third request.
        assert_eq!(fetch(&svc, FetchRequest::get(server.url("/r"))).unwrap().body, b"two");
        assert_eq!(server.heads().len(), 2);
    }

    #[test]
    fn no_store_responses_are_fetched_every_time() {
        let server = Server::start(vec![
            response("200 OK", &["Cache-Control: no-store"], "a"),
            response("200 OK", &["Cache-Control: no-store"], "b"),
        ]);
        let svc = NetService::new().unwrap();
        assert_eq!(fetch(&svc, FetchRequest::get(server.url("/n"))).unwrap().body, b"a");
        assert_eq!(fetch(&svc, FetchRequest::get(server.url("/n"))).unwrap().body, b"b");
        assert!(svc.cache().is_empty());
    }
}
