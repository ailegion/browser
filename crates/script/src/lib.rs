//! Script: the Boa `Context` a document runs in, and the job queue that
//! ties it to the tab's event loop (plan/02-architecture.md, "Tab event
//! loop"). Phase 3 items 1 and 2.
//!
//! JavaScript sees only what this crate registers (plan D01). So far that
//! is the language itself, `console`, `queueMicrotask`, the timers,
//! `requestAnimationFrame`, `window`/`location`/`navigator`/`document`
//! (item 3.1) and the DOM node classes (`dom.rs`, item 3.2). Everything
//! runs on the tab thread; the `Context` is `!Send` and never leaves it.
//!
//! The web event loop in miniature:
//!
//! - A script, a timer callback and an animation frame callback are each a
//!   task. After every task a microtask checkpoint runs the promise jobs
//!   (and `queueMicrotask` jobs) to exhaustion, in order.
//! - Timers are kept here with their due instants; the tab asks for the
//!   next one to wake up for and runs what is due.
//! - Animation frame callbacks queue until the tab runs a frame, before it
//!   paints; callbacks requested during a frame run in the next one.
//! - An error thrown by a task is reported to the console and does not
//!   stop the queue, as in a browser.
//!
//! Module scripts: the document has a module map (URL to module) that Boa
//! consults for every `import`. The tab fetches; this crate never touches
//! the network. A module graph is loaded in rounds (`poll_module`): each
//! round asks Boa to load the graph, which resolves the imports already in
//! the map and reports the ones that are not, the tab fetches those, and
//! the next round goes deeper, until the graph is complete and the module
//! can be linked and evaluated. Boa's loader hook is `async`, but its
//! future cannot outlive one job-queue run without unsafe code, so the
//! hook answers at once from the map and the waiting happens in the tab.
//! A dynamic `import()` waits too: see `ModuleMap::dynamic_import`.

#![forbid(unsafe_code)]

mod attrs;
mod blob;
mod crypto;
mod cssns;
mod custom;
mod cssom;
mod documents;
mod dom;
mod elements;
mod errors;
mod events;
mod fetch;
mod focus;
mod fonts;
mod forms;
mod history;
mod media;
mod animations;
mod mediael;
mod mediafile;
mod mse;
mod members;
mod messaging;
mod mime;
mod observers;
mod perf;
mod reflect;
mod scripts;
mod sheets;
mod sort;
mod storage;
mod urlapi;
mod view;
mod platform;
mod range;
mod traversal;
mod window;
mod xhr;

pub use events::{EventTargetRef, MOUSE_POINTER_ID, UiClass, UiEventInit, forwarded_to_window};
pub use focus::FocusChange;
pub use members::TextSelection;
pub use mse::{MediaAction, MediaControls, VideoUpdate};
pub use fetch::{
    CredentialsMode, NetFailure, NetOp, NetRequest, NetResponseHead, RedirectMode, RequestCache, RequestMode, ResponseKind,
    ScriptReferrer, SyncNet, is_cors_safelisted_request_header,
};
pub use fonts::{FaceRef, FontLoadStatus, FontRequest, ScriptFace};
pub use history::{MAX_HISTORY_ENTRIES, SerializedState};
pub use storage::{StorageAccess, StorageArea};
pub use dom::DomChange;
pub use view::{FeatureDelta, ImageSizeMap, View, dom_box_changes, feature_changes};

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use boa_engine::builtins::promise::PromiseState;
use boa_engine::context::ContextBuilder;
use boa_engine::job::{GenericJob, IntervalJob, Job, JobExecutor, NativeAsyncJob, PromiseJob, TimeoutJob};
use boa_engine::module::{ModuleLoader, ModuleRequest, Referrer, SyntheticModuleInitializer};
use boa_engine::object::builtins::{JsArray, JsFunction};
use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
use boa_engine::property::Attribute;
use boa_engine::vm::CodeBlock;
use boa_engine::Script;
use boa_gc::Gc;
use boa_engine::{
    Context, JsArgs, JsError, JsNativeError, JsResult, JsString, JsValue, Module, NativeFunction, Source, js_string,
};
use boa_gc::{Finalize, Trace};
use boa_runtime::extensions::{ConsoleExtension, MicrotaskExtension, TimeoutExtension};
use boa_runtime::{ConsoleState, Logger};
use browser_dom::{Document, NodeId};
use url::Url;

use crate::dom::{Dom, SharedDom};

/// The stack a thread needs before `allow_deep_recursion` may be called
/// on it. Only reserved address space; pages are committed as used.
pub const DEEP_STACK_BYTES: usize = 256 * 1024 * 1024;
/// Nested calls allowed on such a thread, about what browsers allow.
const DEEP_RECURSION_LIMIT: usize = 10_000;
/// Values the engine's own stack may hold on such a thread.
const DEEP_VALUE_STACK_LIMIT: usize = 1024 * 1024;

thread_local! {
    static DEEP_RECURSION: Cell<bool> = const { Cell::new(false) };
}

/// Say that this thread has a stack of at least `DEEP_STACK_BYTES`, so
/// script engines made on it from now on let calls nest as deep as
/// browsers do. Without it they keep the engine's small default, which
/// is what a default thread stack can take.
pub fn allow_deep_recursion() {
    DEEP_RECURSION.with(|d| d.set(true));
}

/// What a console call was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleLevel {
    Log,
    Info,
    Warn,
    Error,
}

/// One console line, or an uncaught error reported as one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleLine {
    pub level: ConsoleLevel,
    pub text: String,
    /// Where the call was made: the script's address and line, when the
    /// engine knows it.
    pub source: Option<String>,
}

/// Console output kept for the owner to drain.
#[derive(Trace, Finalize)]
struct Collector {
    #[unsafe_ignore_trace]
    lines: Rc<RefCell<Vec<ConsoleLine>>>,
}

impl std::fmt::Debug for Collector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Collector")
    }
}

impl Collector {
    fn push(&self, level: ConsoleLevel, text: String, context: &mut Context) {
        let source = caller_location(context);
        self.lines.borrow_mut().push(ConsoleLine { level, text, source });
    }
}

/// Where the running script is: the first frame of a stack taken now, as
/// the engine writes it (`address:line:column`), without the frame's
/// function name.
fn caller_location(context: &mut Context) -> Option<String> {
    // An error made by script gets the engine's stack: its first frame is
    // this lookup's own, then the console method (native), then the code
    // that called it.
    let stack = context.eval(Source::from_bytes(b"new Error().stack")).ok()?;
    let stack = stack.as_string()?.to_std_string_escaped();
    let callers: String = stack
        .lines()
        .filter(|l| l.trim().starts_with("at ") && !l.contains("(native)"))
        .skip(1)
        .collect::<Vec<_>>()
        .join("\n");
    first_frame(&callers)
}

/// An `Error` given to `console.log` and the others shows with its stack,
/// as Chrome's console shows it: each console method is wrapped
/// (natively, so no script frame is added and the caller's source stays)
/// to pass an error's `stack` text instead of the error.
fn log_errors_with_stacks(context: &mut Context) -> JsResult<()> {
    let Some(console) = context.global_object().get(js_string!("console"), context)?.as_object() else { return Ok(()) };
    for name in ["log", "info", "warn", "error", "debug"] {
        let Some(original) = console.get(JsString::from(name), context)?.as_object().filter(boa_engine::JsObject::is_callable) else { continue };
        let wrapped = FunctionObjectBuilder::new(
            context.realm(),
            NativeFunction::from_copy_closure_with_captures(
                |this, args, original: &boa_engine::JsObject, context| {
                    let error_ctor: JsValue = context.intrinsics().constructors().error().constructor().into();
                    let mut shown = Vec::with_capacity(args.len());
                    for arg in args {
                        let stack = match arg.as_object() {
                            Some(o) if arg.instance_of(&error_ctor, context)? => o.get(js_string!("stack"), context)?.as_string().map(|s| s.to_std_string_escaped()),
                            _ => None,
                        };
                        shown.push(match stack {
                            Some(stack) => {
                                // The stack starts with the error's own line,
                                // as browsers write it.
                                let head = arg.to_string(context)?.to_std_string_escaped();
                                if stack.starts_with(&head) { js_str(&stack) } else { js_str(&format!("{head}\n{stack}")) }
                            }
                            None => arg.clone(),
                        });
                    }
                    original.call(this, &shown, context)
                },
                original,
            ),
        )
        .name(JsString::from(name))
        .length(0)
        .build();
        console.set(JsString::from(name), wrapped, false, context)?;
    }
    Ok(())
}

/// The location in the first `at …` line of a stack as the engine writes
/// it: `at f (address at :line:column)` gives `address at :line:column`.
fn first_frame(stack: &str) -> Option<String> {
    let frame = stack.lines().map(str::trim).find(|l| l.starts_with("at "))?;
    let inner = frame.rsplit_once('(').map_or(frame, |(_, r)| r.trim_end_matches(')'));
    let inner = inner.strip_prefix("at ").unwrap_or(inner).trim();
    (!inner.is_empty()).then(|| inner.to_owned())
}

/// `prefix` and an error as the console shows it (the engine's text
/// carries its position and stack), and its first frame.
fn uncaught_text(prefix: &str, err: &JsError, _context: &mut Context) -> (String, Option<String>) {
    let text = format!("{prefix} {}", errors::describe(err));
    let source = first_frame(&text);
    (text, source)
}

impl Logger for Collector {
    fn log(&self, msg: String, _: &ConsoleState, context: &mut Context) -> JsResult<()> {
        self.push(ConsoleLevel::Log, msg, context);
        Ok(())
    }
    fn info(&self, msg: String, _: &ConsoleState, context: &mut Context) -> JsResult<()> {
        self.push(ConsoleLevel::Info, msg, context);
        Ok(())
    }
    fn warn(&self, msg: String, _: &ConsoleState, context: &mut Context) -> JsResult<()> {
        self.push(ConsoleLevel::Warn, msg, context);
        Ok(())
    }
    fn error(&self, msg: String, _: &ConsoleState, context: &mut Context) -> JsResult<()> {
        self.push(ConsoleLevel::Error, msg, context);
        Ok(())
    }
}

/// A timer, once or repeating.
enum ClockJob {
    Timeout(TimeoutJob),
    Interval(IntervalJob),
}

impl ClockJob {
    fn cancelled(&self) -> bool {
        match self {
            ClockJob::Timeout(t) => t.cancelled(),
            ClockJob::Interval(i) => i.cancelled(),
        }
    }
}

/// The job executor: microtasks in order, timers by due instant, the rest
/// as it comes. Boa hands every job here through `Context::enqueue_job`.
#[derive(Default)]
struct WebExecutor {
    microtasks: RefCell<VecDeque<PromiseJob>>,
    generic: RefCell<VecDeque<GenericJob>>,
    async_jobs: RefCell<Vec<NativeAsyncJob>>,
    /// Keyed by due instant, then by a sequence number so equal instants
    /// keep their order.
    timers: RefCell<BTreeMap<(Instant, u64), ClockJob>>,
    seq: Cell<u64>,
    /// Errors thrown by jobs, for the console.
    errors: RefCell<Vec<String>>,
    /// The module map, for the dynamic imports that wait on a fetch: a
    /// checkpoint settles those whose module has arrived.
    imports: RefCell<std::rc::Weak<ModuleMap>>,
}

/// How many times a native async job is polled before it is given up on.
/// Nothing registered so far waits on anything outside the thread.
const ASYNC_POLL_LIMIT: u32 = 100_000;

impl WebExecutor {
    fn insert_timer(&self, due: Instant, job: ClockJob) {
        let seq = self.seq.get();
        self.seq.set(seq + 1);
        self.timers.borrow_mut().insert((due, seq), job);
    }

    /// HTML's "report an exception" for what a job threw: the `error`
    /// event, then the console unless a listener handled it.
    fn report(&self, what: &str, err: &boa_engine::JsError, context: &mut Context) {
        if errors::fire_error_event(err, context) {
            return;
        }
        self.errors.borrow_mut().push(format!("Uncaught {what}{}", errors::describe(err)));
    }

    /// A microtask checkpoint: run promise jobs and generic jobs until none
    /// are left, including those they enqueue. An error is reported and
    /// the checkpoint goes on.
    fn checkpoint(&self, context: &mut Context) {
        loop {
            let async_jobs = std::mem::take(&mut *self.async_jobs.borrow_mut());
            // An async job may enqueue more (module graph loading does, one
            // level of imports per job), so a round that ran any goes on.
            let ran_async = !async_jobs.is_empty();
            for job in async_jobs {
                if let Some(Err(err)) = poll_to_completion(job, context) {
                    self.report("(in async job) ", &err, context);
                }
            }
            let next = self.microtasks.borrow_mut().pop_front();
            if let Some(job) = next {
                if let Err(err) = job.call(context) {
                    self.report("(in promise) ", &err, context);
                }
                continue;
            }
            let next = self.generic.borrow_mut().pop_front();
            if let Some(job) = next {
                if let Err(err) = job.call(context) {
                    self.report("", &err, context);
                }
                continue;
            }
            if ran_async {
                continue;
            }
            // Settling a waiting `import()` enqueues its reactions.
            let imports = self.imports.borrow().upgrade();
            if imports.is_some_and(|map| map.advance_imports(context)) {
                continue;
            }
            break;
        }
        context.clear_kept_objects();
    }

    /// The earliest live timer. Cancelled ones are dropped on the way, so
    /// a cleared timer never wakes the tab.
    fn next_timer(&self) -> Option<Instant> {
        let mut timers = self.timers.borrow_mut();
        timers.retain(|_, job| !job.cancelled());
        timers.keys().next().map(|(due, _)| *due)
    }

    /// Run every timer due at `now`, each as a task with its own
    /// checkpoint. Returns how many ran.
    fn run_due_timers(&self, context: &mut Context, now: Instant) -> usize {
        let mut ran = 0;
        loop {
            let due = {
                let mut timers = self.timers.borrow_mut();
                let Some(&(when, seq)) = timers.keys().next() else { break };
                if when > now {
                    break;
                }
                timers.remove(&(when, seq))
            };
            let Some(job) = due else { break };
            match job {
                ClockJob::Timeout(t) => {
                    if t.cancelled() {
                        continue;
                    }
                    if let Err(err) = t.call(context) {
                        self.report("", &err, context);
                    }
                }
                ClockJob::Interval(i) => {
                    if i.cancelled() {
                        continue;
                    }
                    if let Err(err) = i.call(context) {
                        self.report("", &err, context);
                    }
                    // The callback may have cleared its own interval.
                    if !i.cancelled() {
                        let interval = Duration::from_millis(i.interval().as_millis());
                        // Repeat from now, never in the past, so a slow
                        // callback cannot pile up runs.
                        self.insert_timer(now + interval.max(Duration::from_millis(1)), ClockJob::Interval(i));
                    }
                }
            }
            ran += 1;
            self.checkpoint(context);
        }
        ran
    }
}

/// Drive a native async job to its end on this thread. `None` if it did
/// not finish within the poll limit; it is then dropped.
fn poll_to_completion(job: NativeAsyncJob, context: &mut Context) -> Option<JsResult<JsValue>> {
    use std::task::{Context as TaskContext, Poll, Waker};
    let cell = RefCell::new(context);
    let mut future = job.call(&cell);
    let waker = Waker::noop();
    let mut cx = TaskContext::from_waker(waker);
    for _ in 0..ASYNC_POLL_LIMIT {
        if let Poll::Ready(result) = std::pin::Pin::new(&mut future).poll(&mut cx) {
            return Some(result);
        }
    }
    None
}

impl JobExecutor for WebExecutor {
    fn enqueue_job(self: Rc<Self>, job: Job, _context: &mut Context) {
        match job {
            Job::PromiseJob(p) => self.microtasks.borrow_mut().push_back(p),
            Job::GenericJob(g) => self.generic.borrow_mut().push_back(g),
            Job::AsyncJob(a) => self.async_jobs.borrow_mut().push(a),
            Job::TimeoutJob(t) => {
                let due = Instant::now() + Duration::from_millis(t.timeout().as_millis());
                self.insert_timer(due, ClockJob::Timeout(t));
            }
            Job::IntervalJob(i) => {
                let due = Instant::now() + Duration::from_millis(i.interval().as_millis().max(1));
                self.insert_timer(due, ClockJob::Interval(i));
            }
            // Omitting cleanup is allowed by the specification.
            Job::FinalizationRegistryCleanupJob(_) => {}
            _ => {}
        }
    }

    fn run_jobs(self: Rc<Self>, context: &mut Context) -> JsResult<()> {
        self.checkpoint(context);
        Ok(())
    }
}

/// Animation frame callbacks waiting for the next frame.
#[derive(Default)]
struct Frames {
    next_id: u32,
    pending: Vec<(u32, JsFunction)>,
}

type SharedFrames = Rc<RefCell<Frames>>;

fn request_animation_frame(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let callback = args
        .get_or_undefined(0)
        .as_object()
        .and_then(|o| JsFunction::from_object(o.clone()))
        .ok_or_else(|| {
            boa_engine::JsNativeError::typ().with_message("requestAnimationFrame needs a function")
        })?;
    let frames = context
        .get_data::<SharedFrames>()
        .cloned()
        .ok_or_else(|| boa_engine::JsNativeError::error().with_message("no frame queue"))?;
    let mut frames = frames.borrow_mut();
    frames.next_id += 1;
    let id = frames.next_id;
    frames.pending.push((id, callback));
    Ok(JsValue::from(id))
}

fn cancel_animation_frame(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = args.get_or_undefined(0).to_u32(context)?;
    if let Some(frames) = context.get_data::<SharedFrames>().cloned() {
        frames.borrow_mut().pending.retain(|(i, _)| *i != id);
    }
    Ok(JsValue::undefined())
}

/// The document's module map: every module script fetched for the
/// document, by URL, and the ones that failed to fetch or parse. Boa asks
/// it for imports. A static import of a URL in neither map is recorded
/// as missing and fails for now, and the tab fetches it (see
/// `ScriptHost::poll_module`). A dynamic `import()` of a module whose
/// graph is not all in the map waits: see `ModuleMap::dynamic_import`.
#[derive(Default)]
struct ModuleMap {
    /// The document's URL: the base for imports from a classic script
    /// that has no URL of its own.
    base: Option<Url>,
    modules: RefCell<HashMap<Url, Module>>,
    failed: RefCell<HashMap<Url, Failure>>,
    /// Set while the host loads a graph (`load_graph`): the loader is
    /// then asked for static imports only, and outside it for dynamic
    /// ones only.
    static_phase: Cell<bool>,
    /// The modules whose whole graph is in the map: loading one again
    /// asks the loader nothing.
    loaded: RefCell<HashSet<Url>>,
    /// The `import()` calls waiting for a fetch.
    waiters: ImportWaiters,
    /// The stand-in module each call site (importer and specifier) was
    /// given when its module was not ready (`dynamic_import`).
    stand_ins: RefCell<Vec<(ImportSite, JsString, Module)>>,
    /// Counts the answers the map got (`module_fetched`): a waiter is
    /// tried again only after a new one.
    generation: Cell<u64>,
    executor: Rc<WebExecutor>,
    rejections: Rc<RejectionTracker>,
    /// Modules asked for that are in neither map, since last taken.
    missing: RefCell<Vec<ModuleFetch>>,
    /// Each fetched module's fetch options' referrer policy, by URL (the
    /// module map's key): an import's fetch takes its importer's (HTML's
    /// descendant script fetch options).
    policies: RefCell<HashMap<Url, browser_ipc_types::ReferrerPolicy>>,
    /// Inline module scripts (which share the document's URL as path):
    /// each one's base URL and its element's `referrerpolicy`.
    inline_modules: RefCell<HashMap<Module, (Url, browser_ipc_types::ReferrerPolicy)>>,
    /// Every classic script run, known by its code block (a script has
    /// no other identity): its base URL (its own URL, or the document's
    /// base URL for an inline one) and its element's `referrerpolicy`,
    /// for a dynamic `import()` from it. The script is kept so its code
    /// block is never freed and reused.
    classic: RefCell<Vec<ClassicScript>>,
}

/// A classic script run (`ModuleMap::classic`).
#[derive(Debug)]
struct ClassicScript {
    /// Kept so its code block stays its own.
    _script: Script,
    code: Gc<CodeBlock>,
    base: Url,
    policy: browser_ipc_types::ReferrerPolicy,
}

/// A module the map needs fetched: its URL, the `Referer` source (the
/// importing module's or classic script's URL; none for the document's,
/// an inline script) and the referrer policy of its fetch options
/// (`Empty`: the document's).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleFetch {
    pub url: Url,
    pub referrer: Option<Url>,
    pub policy: browser_ipc_types::ReferrerPolicy,
}

impl std::fmt::Debug for ModuleMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModuleMap")
            .field("modules", &self.modules.borrow().len())
            .field("failed", &self.failed.borrow().len())
            .finish()
    }
}

impl ModuleLoader for ModuleMap {
    fn load_imported_module(
        self: Rc<Self>,
        referrer: Referrer,
        request: ModuleRequest,
        context: &RefCell<&mut Context>,
    ) -> impl Future<Output = JsResult<Module>> {
        let specifier = request.specifier().to_std_string_escaped();
        // The importing script: its base URL (the specifier's base and the
        // fetch's `Referer`, HTML's "referencing script's base URL") and
        // its fetch options' referrer policy, which the import's inherit.
        let importer: Option<(Url, browser_ipc_types::ReferrerPolicy)> = match &referrer {
            Referrer::Module(m) => self.inline_modules.borrow().get(m).cloned().or_else(|| {
                // A fetched module's path is its URL (`parse_module`).
                let url = Url::parse(&m.path()?.to_string_lossy()).ok()?;
                let policy = self.policies.borrow().get(&url).copied().unwrap_or_default();
                Some((url, policy))
            }),
            Referrer::Script(s) => {
                let code = s.codeblock(&mut context.borrow_mut()).ok();
                code.and_then(|code| {
                    self.classic
                        .borrow()
                        .iter()
                        .find(|c| Gc::ptr_eq(&c.code, &code))
                        .map(|c| (c.base.clone(), c.policy))
                })
            }
            Referrer::Realm(_) => None,
        };
        // No importing script (an event handler, a timer's string): the
        // document base URL now.
        let base = importer.as_ref().map(|(u, _)| u.clone()).or_else(|| {
            crate::dom::dom(&mut context.borrow_mut()).ok().and_then(|d| d.borrow().doc.base_url.clone()).or_else(|| self.base.clone())
        });
        let policy = importer.as_ref().map_or(browser_ipc_types::ReferrerPolicy::Empty, |(_, p)| *p);
        let referrer_url = importer.map(|(u, _)| u);
        let result = match resolve_module_specifier(&specifier, base.as_ref()) {
            None => Err(JsNativeError::typ()
                .with_message(format!(
                    "Failed to resolve module specifier \"{specifier}\". Relative references must start with \"/\", \"./\", or \"../\"."
                ))
                .into()),
            Some(url) => {
                let fetch = ModuleFetch {
                    url,
                    referrer: referrer_url,
                    policy,
                };
                if self.static_phase.get() {
                    self.static_import(fetch)
                } else {
                    let site = match &referrer {
                        Referrer::Module(m) => ImportSite::Module(m.clone()),
                        Referrer::Script(s) => s.codeblock(&mut context.borrow_mut()).map_or(ImportSite::Realm, ImportSite::Script),
                        Referrer::Realm(_) => ImportSite::Realm,
                    };
                    self.dynamic_import(fetch, site, request.specifier().clone(), &mut context.borrow_mut())
                }
            }
        };
        std::future::ready(result)
    }
}

/// Why a URL has no module and never will: the fetch failed (the text
/// of a `TypeError`), or the source did not parse (its `SyntaxError`,
/// the same object for every importer).
#[derive(Clone)]
enum Failure {
    Fetch(String),
    Parse(JsValue),
}

impl Failure {
    fn error(&self) -> JsError {
        match self {
            Failure::Fetch(why) => JsNativeError::typ().with_message(why.clone()).into(),
            Failure::Parse(error) => JsError::from_opaque(error.clone()),
        }
    }
}

/// An `import()` whose module was not ready: the functions that settle
/// its promise, held until the module's graph is in the map.
struct ImportWaiter {
    url: Url,
    resolve: JsFunction,
    reject: JsFunction,
    /// The map's generation when the module was last looked for.
    tried: Option<u64>,
}

type ImportWaiters = RefCell<Vec<ImportWaiter>>;

/// Who called `import()`: a module, a classic script (known by its code
/// block) or code with no script of its own.
enum ImportSite {
    Module(Module),
    Script(Gc<CodeBlock>),
    Realm,
}

impl ImportSite {
    fn is(&self, other: &ImportSite) -> bool {
        match (self, other) {
            (ImportSite::Module(a), ImportSite::Module(b)) => a == b,
            (ImportSite::Script(a), ImportSite::Script(b)) => Gc::ptr_eq(a, b),
            (ImportSite::Realm, ImportSite::Realm) => true,
            _ => false,
        }
    }
}

/// How a module's graph stands after a loading round.
enum GraphLoad {
    /// Every module of the graph is in the map.
    Ready,
    /// These are not; the round failed for now.
    Fetch(Vec<ModuleFetch>),
    /// The graph cannot load: the reason the load was rejected with.
    Failed(JsError),
}

/// Where an `import()`'s module stands.
enum ImportState {
    Ready(Module),
    Waiting,
    Failed(JsError),
}

impl ModuleMap {
    /// A static import, asked for during a loading round: the module
    /// from the map, or an error. A URL not answered yet is recorded as
    /// missing; the round fails and is run again once it is fetched.
    fn static_import(&self, fetch: ModuleFetch) -> JsResult<Module> {
        if let Some(module) = self.modules.borrow().get(&fetch.url) {
            return Ok(module.clone());
        }
        if let Some(failure) = self.failed.borrow().get(&fetch.url) {
            return Err(failure.error());
        }
        let message = format!("module {} is not loaded yet", fetch.url);
        self.want(fetch);
        Err(JsNativeError::typ().with_message(message).into())
    }

    /// Record a module to fetch; its fetch options' policy is its first
    /// importer's.
    fn want(&self, fetch: ModuleFetch) {
        self.policies.borrow_mut().entry(fetch.url.clone()).or_insert(fetch.policy);
        self.missing.borrow_mut().push(fetch);
    }

    /// A dynamic `import()`. The engine is given the module only when
    /// its whole graph is in the map, so the load it then runs asks for
    /// nothing. Otherwise the promise must stay pending while the tab
    /// fetches, and the engine's loader hook cannot wait (its future
    /// borrows the context, so it cannot outlive a job-queue run without
    /// unsafe code). The engine gets a stand-in module instead, whose
    /// only export is `then`: resolving the `import()` promise with the
    /// stand-in's namespace calls that `then` with the promise's
    /// resolving functions, which are kept (`ImportWaiter`) and called
    /// with the real module's namespace, or its error, once the graph
    /// has loaded and run (`settle_import`, `advance_imports`). The
    /// stand-in is never seen by script.
    ///
    /// The engine records the module it was given for a specifier of an
    /// importing script and requires the same one every time, so a call
    /// site that got a stand-in keeps it (`stand_ins`): its later
    /// imports settle through `then` too, one microtask later than an
    /// import that is given the module itself.
    fn dynamic_import(&self, fetch: ModuleFetch, site: ImportSite, specifier: JsString, context: &mut Context) -> JsResult<Module> {
        let kept = self.stand_ins.borrow().iter().find(|(s, text, _)| s.is(&site) && *text == specifier).map(|(_, _, m)| m.clone());
        if let Some(stand_in) = kept {
            return Ok(stand_in);
        }
        match self.import_state(&fetch.url, context) {
            ImportState::Ready(module) => Ok(module),
            ImportState::Failed(error) => Err(error),
            ImportState::Waiting => {
                let url = fetch.url.clone();
                if !self.modules.borrow().contains_key(&url) {
                    self.want(fetch);
                }
                let stand_in = stand_in_module(&url, context);
                self.stand_ins.borrow_mut().push((site, specifier, stand_in.clone()));
                Ok(stand_in)
            }
        }
    }

    /// A stand-in's `then` was called with an `import()` promise's
    /// resolving functions: settle it now if the module is answered and
    /// its graph is in the map, or keep it for `advance_imports`.
    fn settle_import(&self, mut waiter: ImportWaiter, context: &mut Context) {
        match self.import_state(&waiter.url, context) {
            ImportState::Waiting => {
                waiter.tried = Some(self.generation.get());
                self.waiters.borrow_mut().push(waiter);
            }
            ImportState::Failed(error) => reject_import(&waiter.reject, error, context),
            ImportState::Ready(module) => self.finish_import(&module, &waiter, context),
        }
    }

    /// Whether `url`'s module can be linked and run now. A module in the
    /// map gets a loading round here; the fetches it asks for are left
    /// for the tab (`ScriptHost::take_module_requests`).
    fn import_state(&self, url: &Url, context: &mut Context) -> ImportState {
        let failure = self.failed.borrow().get(url).cloned();
        if let Some(failure) = failure {
            return ImportState::Failed(failure.error());
        }
        let module = self.modules.borrow().get(url).cloned();
        let Some(module) = module else {
            return ImportState::Waiting;
        };
        if self.loaded.borrow().contains(url) {
            return ImportState::Ready(module);
        }
        match self.load_graph(&module, context) {
            GraphLoad::Ready => {
                self.loaded.borrow_mut().insert(url.clone());
                ImportState::Ready(module)
            }
            GraphLoad::Fetch(missing) => {
                self.missing.borrow_mut().extend(missing);
                ImportState::Waiting
            }
            GraphLoad::Failed(error) => ImportState::Failed(error),
        }
    }

    /// One round of loading `module`'s graph from the map. Only the jobs
    /// the load itself enqueues run here (the loader hook, once per
    /// import), no script: so every question the loader gets during the
    /// round is a static import. The jobs and the missing modules that
    /// were already waiting are put back untouched.
    fn load_graph(&self, module: &Module, context: &mut Context) -> GraphLoad {
        let waiting_jobs = std::mem::take(&mut *self.executor.async_jobs.borrow_mut());
        let waiting_missing = std::mem::take(&mut *self.missing.borrow_mut());
        let outer = self.static_phase.replace(true);
        let promise = module.load(context);
        // A round that waits on a fetch rejects, and the state is read
        // here: not an unhandled rejection.
        let ignore = FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(|_, _, _| Ok(JsValue::undefined()))).build();
        let _ = promise.catch(ignore, context);
        self.rejections.forget(&boa_engine::JsObject::from(promise.clone()), context);
        loop {
            let jobs = std::mem::take(&mut *self.executor.async_jobs.borrow_mut());
            if jobs.is_empty() {
                break;
            }
            for job in jobs {
                if let Some(Err(err)) = poll_to_completion(job, context) {
                    self.executor.report("(in async job) ", &err, context);
                }
            }
        }
        self.static_phase.set(outer);
        let missing = std::mem::replace(&mut *self.missing.borrow_mut(), waiting_missing);
        {
            let mut jobs = self.executor.async_jobs.borrow_mut();
            let later = std::mem::replace(&mut *jobs, waiting_jobs);
            jobs.extend(later);
        }
        self.rejections.forget(&boa_engine::JsObject::from(promise.clone()), context);
        match promise.state() {
            PromiseState::Fulfilled(_) => GraphLoad::Ready,
            PromiseState::Rejected(reason) => {
                let mut seen = HashSet::new();
                let missing: Vec<ModuleFetch> = missing.into_iter().filter(|m| seen.insert(m.url.clone())).collect();
                if missing.is_empty() {
                    GraphLoad::Failed(JsError::from_opaque(reason))
                } else {
                    GraphLoad::Fetch(missing)
                }
            }
            // The loader answers at once, so a round settles in its jobs.
            PromiseState::Pending => GraphLoad::Failed(JsNativeError::typ().with_message("module graph load did not settle").into()),
        }
    }

    /// Settle the waiting `import()` calls whose module has been
    /// answered since they were last tried: link and run a loaded graph
    /// and resolve with its namespace, or reject with why it cannot
    /// load. Returns whether any was settled (its reactions are queued).
    fn advance_imports(&self, context: &mut Context) -> bool {
        let waiting = std::mem::take(&mut *self.waiters.borrow_mut());
        if waiting.is_empty() {
            return false;
        }
        let generation = self.generation.get();
        let mut progressed = false;
        let mut keep = Vec::new();
        for mut waiter in waiting {
            if waiter.tried == Some(generation) {
                keep.push(waiter);
                continue;
            }
            match self.import_state(&waiter.url, context) {
                ImportState::Waiting => {
                    waiter.tried = Some(generation);
                    keep.push(waiter);
                }
                ImportState::Failed(error) => {
                    reject_import(&waiter.reject, error, context);
                    progressed = true;
                }
                ImportState::Ready(module) => {
                    self.finish_import(&module, &waiter, context);
                    progressed = true;
                }
            }
        }
        let mut waiters = self.waiters.borrow_mut();
        keep.append(&mut waiters);
        *waiters = keep;
        progressed
    }

    /// ECMAScript's ContinueDynamicImport from the link on, for a module
    /// whose graph is loaded: link, evaluate, then resolve the promise
    /// with the namespace or reject it with the error.
    fn finish_import(&self, module: &Module, waiter: &ImportWaiter, context: &mut Context) {
        if let Err(error) = module.link(context) {
            reject_import(&waiter.reject, error, context);
            return;
        }
        let promise = match module.evaluate(context) {
            Ok(promise) => promise,
            Err(error) => {
                reject_import(&waiter.reject, error, context);
                return;
            }
        };
        // Already run (a call site that keeps its stand-in): settle now,
        // with no further turn.
        match promise.state() {
            PromiseState::Fulfilled(_) => {
                let namespace = module.namespace(context);
                let _ = waiter.resolve.call(&JsValue::undefined(), &[namespace.into()], context);
                return;
            }
            PromiseState::Rejected(reason) => {
                self.rejections.forget(&boa_engine::JsObject::from(promise), context);
                let _ = waiter.reject.call(&JsValue::undefined(), &[reason], context);
                return;
            }
            PromiseState::Pending => {}
        }
        let fulfilled = FunctionObjectBuilder::new(
            context.realm(),
            NativeFunction::from_copy_closure_with_captures(
                |_, _, (module, resolve): &(Module, JsFunction), context| {
                    let namespace = module.namespace(context);
                    resolve.call(&JsValue::undefined(), &[namespace.into()], context)
                },
                (module.clone(), waiter.resolve.clone()),
            ),
        )
        .build();
        let rejected = FunctionObjectBuilder::new(
            context.realm(),
            NativeFunction::from_copy_closure_with_captures(
                |_, args, reject: &JsFunction, context| reject.call(&JsValue::undefined(), &[args.get_or_undefined(0).clone()], context),
                waiter.reject.clone(),
            ),
        )
        .build();
        let _ = promise.then(Some(fulfilled), Some(rejected), context);
        // The rejection is passed on to the `import()` promise.
        self.rejections.forget(&boa_engine::JsObject::from(promise), context);
    }
}

fn reject_import(reject: &JsFunction, error: JsError, context: &mut Context) {
    let reason = error.into_opaque(context).unwrap_or_else(|_| JsValue::undefined());
    let _ = reject.call(&JsValue::undefined(), &[reason], context);
}

/// The stand-in module for an `import()` that has to wait
/// (`ModuleMap::dynamic_import`): its `then` export hands the promise's
/// resolving functions to the map's waiters.
fn stand_in_module(url: &Url, context: &mut Context) -> Module {
    let then = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure_with_captures(
            |_, args, url: &JsString, context| {
                let function = |v: &JsValue| v.as_object().and_then(|o| JsFunction::from_object(o.clone()));
                let map = context.get_data::<Rc<ModuleMap>>().cloned();
                if let (Some(map), Some(resolve), Some(reject), Ok(url)) = (
                    map,
                    function(args.get_or_undefined(0)),
                    function(args.get_or_undefined(1)),
                    Url::parse(&url.to_std_string_escaped()),
                ) {
                    let waiter = ImportWaiter {
                        url,
                        resolve,
                        reject,
                        tried: None,
                    };
                    map.settle_import(waiter, context);
                }
                Ok(JsValue::undefined())
            },
            JsString::from(url.as_str()),
        ),
    )
    .name(js_string!("then"))
    .length(2)
    .build();
    Module::synthetic(
        &[js_string!("then")],
        SyntheticModuleInitializer::from_copy_closure_with_captures(
            |module, then: &JsFunction, _| module.set_export(&js_string!("then"), then.clone().into()),
            then,
        ),
        None,
        None,
        context,
    )
}

/// HTML's "resolve a module specifier" without import maps: an absolute
/// URL, or a reference starting with `/`, `./` or `../` against the base.
/// Bare specifiers do not resolve.
fn resolve_module_specifier(specifier: &str, base: Option<&Url>) -> Option<Url> {
    if let Ok(url) = Url::parse(specifier) {
        return Some(url);
    }
    if specifier.starts_with('/') || specifier.starts_with("./") || specifier.starts_with("../") {
        return base?.join(specifier).ok();
    }
    None
}

/// A module script of the document: parsed, then loading its dependency
/// graph through `ScriptHost::poll_module`, then ready to run.
pub struct ModuleScript {
    module: Module,
    url: Url,
    ready: bool,
}

impl std::fmt::Debug for ModuleScript {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModuleScript")
            .field("url", &self.url.as_str())
            .field("ready", &self.ready)
            .finish()
    }
}

impl ModuleScript {
    /// The graph is loaded and the module can run.
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn url(&self) -> &Url {
        &self.url
    }
}

/// Where a module graph's loading stands after a `poll_module` round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModuleProgress {
    /// Every module in the graph is in the map; the script can run.
    Ready,
    /// These modules are not in the map; fetch them and poll again once
    /// they have been passed to `module_fetched`.
    Fetch(Vec<ModuleFetch>),
    /// The graph cannot load: a specifier that does not resolve, a fetch
    /// that failed, or a dependency that does not parse.
    Failed(String),
}

// ----- window, location, navigator, document (Phase 3 item 3.1) -----

/// What the bindings tell scripts about the document. The tab keeps it
/// current through `ScriptHost::set_document_info`.
#[derive(Debug, Clone, Default)]
pub struct DocumentInfo {
    pub url: Option<Url>,
    pub title: String,
    /// `loading`, `interactive` or `complete`.
    pub ready_state: String,
    pub user_agent: String,
    /// The encoding the document was decoded with, by its standard name
    /// (`UTF-8`, `windows-1252`).
    pub charset: String,
    /// Whether the parser put the document in quirks mode.
    pub quirks: bool,
    /// The referrer the document's load determined (`document.referrer`).
    pub referrer: Option<Url>,
}

/// Something a script asked of the document or the tab, collected for
/// the tab to act on after the script ran (`ScriptHost::take_requests`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostRequest {
    /// `location.href = `, `location.assign` (`replace` false) or
    /// `location.replace` (`replace` true).
    Navigate { url: Url, replace: bool },
    /// `location.reload()`.
    Reload,
    /// `document.title = `. The script has already changed the document
    /// (so a `MutationObserver` sees it in the same task); the tab tells
    /// the shell.
    SetTitle(String),
    /// `history.pushState` (`replace` false) or `history.replaceState`:
    /// the document's URL is now `url`, and its entry (a new one, or the
    /// current one) carries `state`. Nothing loads and no event fires.
    PushState { url: Url, state: SerializedState, replace: bool },
    /// A script's `location` change within the document (HTML's
    /// "navigate to a fragment"): the script has adopted `url`, moved its
    /// history to a new entry (or `replace`d the current one) with no
    /// state and fired `popstate`; the tab records the entry and scrolls
    /// to the fragment, firing nothing.
    FragmentNavigate { url: Url, replace: bool },
    /// `history.go(delta)`, `back()` (-1) and `forward()` (1): traverse
    /// the session history, if there is an entry that far.
    Traverse { delta: i32 },
    /// `history.scrollRestoration = `: the current entry's mode.
    ScrollRestoration { manual: bool },
    /// A form's planned navigation (HTML §4.10.22.3, "Working sites
    /// first" line 8): to `url`, with `post` as the body of a POST, in the
    /// navigable `target` names (`_self` and the empty string: this tab).
    /// A later submission of the same form in the task replaced any
    /// earlier one; the tab navigates after the script's other requests.
    Submit {
        form: NodeId,
        url: Url,
        post: Option<browser_dom::forms::PostResource>,
        target: String,
        noreferrer: bool,
    },
    /// A `<script>` a script inserted names an external script (HTML's
    /// "prepare the script element"): the tab fetches it and runs it, as
    /// soon as it arrives or, `in_order`, after those asked for before it.
    LoadScript {
        node: NodeId,
        url: Url,
        module: bool,
        in_order: bool,
        policy: browser_ipc_types::ReferrerPolicy,
    },
    /// An inline module script a script inserted: the tab loads its graph
    /// and runs it.
    InlineModule {
        node: NodeId,
        source: String,
        in_order: bool,
        policy: browser_ipc_types::ReferrerPolicy,
    },
    /// A `<script>` a script inserted has a `src` that names nothing: an
    /// `error` event is fired at it, as a task.
    ScriptError { node: NodeId },
}

/// The browser's cookie jar as `document.cookie` sees it (HTML §7.9.2,
/// "cookie-string" and "set-cookie-string" of the non-HTTP API): the
/// tab implements it over the net crate's jar.
pub trait CookieAccess {
    /// The cookies for `url` a script may read, `; `-separated; empty
    /// when none.
    fn cookie_string(&self, url: &Url) -> String;
    /// Store a cookie a script set for `url`.
    fn set_cookie(&self, url: &Url, value: &str);
}

#[derive(Default)]
struct HostState {
    info: DocumentInfo,
    requests: Vec<HostRequest>,
    cookies: Option<Rc<dyn CookieAccess>>,
    navigation_rate: Rc<NavigationRateLimit>,
}

/// Firefox's limit on History and Location navigations (200 in 10 s): a
/// script calling past it gets a `SecurityError` and nothing happens.
/// Kept by the tab, so it outlives a document, as Firefox's counter does
/// for the browsing context.
#[derive(Debug)]
pub struct NavigationRateLimit {
    /// When the current span began and how many calls it has counted.
    span: std::cell::Cell<Option<(std::time::Instant, u32)>>,
}

impl Default for NavigationRateLimit {
    fn default() -> Self {
        Self { span: std::cell::Cell::new(None) }
    }
}

impl NavigationRateLimit {
    pub const COUNT: u32 = 200;
    pub const SPAN: std::time::Duration = std::time::Duration::from_secs(10);

    /// Count a call at `now`; false when it is past the limit. A span
    /// starts at the first call and ends `SPAN` later.
    pub fn allow(&self, now: std::time::Instant) -> bool {
        let (start, count) = match self.span.get() {
            Some((start, count)) if now.duration_since(start) < Self::SPAN => (start, count),
            _ => (now, 0),
        };
        let count = count.saturating_add(1);
        self.span.set(Some((start, count)));
        count <= Self::COUNT
    }
}

/// Count a History or Location navigation; past the limit, the
/// `SecurityError` it throws.
pub(crate) fn check_navigation_rate(context: &mut Context) -> JsResult<()> {
    let limit = host_state(context)?.borrow().navigation_rate.clone();
    if limit.allow(std::time::Instant::now()) {
        return Ok(());
    }
    Err(dom::dom_exception(
        "SecurityError",
        "Too many calls to Location or History APIs within a short timeframe.",
        context,
    ))
}

type SharedHost = Rc<RefCell<HostState>>;

pub(crate) fn host_state(context: &mut Context) -> JsResult<SharedHost> {
    context
        .get_data::<SharedHost>()
        .cloned()
        .ok_or_else(|| JsNativeError::error().with_message("no document").into())
}

pub(crate) fn current_url(info: &DocumentInfo) -> Url {
    info.url
        .clone()
        .unwrap_or_else(|| Url::parse("about:blank").expect("static url"))
}

pub(crate) fn js_str(s: &str) -> JsValue {
    JsString::from(s).into()
}

// Parts of `location`, by number so one getter serves them all.
const LOC_HREF: u8 = 0;
const LOC_PROTOCOL: u8 = 1;
const LOC_HOST: u8 = 2;
const LOC_HOSTNAME: u8 = 3;
const LOC_PORT: u8 = 4;
const LOC_PATHNAME: u8 = 5;
const LOC_SEARCH: u8 = 6;
const LOC_HASH: u8 = 7;
const LOC_ORIGIN: u8 = 8;

fn location_get(_: &JsValue, _: &[JsValue], part: &u8, context: &mut Context) -> JsResult<JsValue> {
    let host = host_state(context)?;
    let url = current_url(&host.borrow().info);
    let s = match *part {
        LOC_HREF => url.as_str().to_owned(),
        LOC_PROTOCOL => format!("{}:", url.scheme()),
        LOC_HOST => match (url.host_str(), url.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_owned(),
            _ => String::new(),
        },
        LOC_HOSTNAME => url.host_str().unwrap_or("").to_owned(),
        LOC_PORT => url.port().map(|p| p.to_string()).unwrap_or_default(),
        LOC_PATHNAME => url.path().to_owned(),
        LOC_SEARCH => url.query().filter(|q| !q.is_empty()).map(|q| format!("?{q}")).unwrap_or_default(),
        LOC_HASH => url.fragment().filter(|f| !f.is_empty()).map(|f| format!("#{f}")).unwrap_or_default(),
        _ => url.origin().ascii_serialization(),
    };
    Ok(js_str(&s))
}

// What a `location` setter or method does.
const NAV_ASSIGN: u8 = 0;
const NAV_REPLACE: u8 = 1;
const NAV_HASH: u8 = 2;
const NAV_RELOAD: u8 = 3;

fn location_set(_: &JsValue, args: &[JsValue], what: &u8, context: &mut Context) -> JsResult<JsValue> {
    check_navigation_rate(context)?;
    let host = host_state(context)?;
    if *what == NAV_RELOAD {
        host.borrow_mut().requests.push(HostRequest::Reload);
        return Ok(JsValue::undefined());
    }
    let target = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    // A URL resolves against the API base URL (the document base URL);
    // `hash` changes the document's own URL.
    let api_base = crate::fetch::api_base_url(context)?;
    let current = current_url(&host.borrow().info);
    let url = if *what == NAV_HASH {
        // One leading `#` goes; the same fragment navigates nowhere.
        let mut url = current.clone();
        url.set_fragment(Some(target.strip_prefix('#').unwrap_or(&target)));
        if url.fragment() == current.fragment() {
            return Ok(JsValue::undefined());
        }
        url
    } else {
        api_base.unwrap_or_else(|| current.clone()).join(&target).map_err(|_| {
            JsNativeError::syntax().with_message(format!("Failed to navigate: \"{target}\" is not a valid URL"))
        })?
    };
    let replace = *what == NAV_REPLACE;
    // The document's own URL with a fragment: HTML's "navigate to a
    // fragment", done now, `popstate` included.
    let without = |u: &Url| {
        let mut u = u.clone();
        u.set_fragment(None);
        u
    };
    if url.fragment().is_some() && without(&url) == without(&current) {
        history::navigate_to_fragment(url, replace, context)?;
        return Ok(JsValue::undefined());
    }
    host.borrow_mut().requests.push(HostRequest::Navigate { url, replace });
    Ok(JsValue::undefined())
}

// Parts of `document`.
pub(crate) const DOC_URL: u8 = 0;
pub(crate) const DOC_READY_STATE: u8 = 1;
pub(crate) const DOC_TITLE: u8 = 2;
pub(crate) const DOC_CHARSET: u8 = 3;
pub(crate) const DOC_COMPAT_MODE: u8 = 4;
pub(crate) const DOC_DOMAIN: u8 = 5;
pub(crate) const DOC_REFERRER: u8 = 6;

pub(crate) fn document_get(this: &JsValue, _: &[JsValue], part: &u8, context: &mut Context) -> JsResult<JsValue> {
    if let Some(value) = documents::other_document_get(this, *part, context)? {
        return Ok(value);
    }
    let host = host_state(context)?;
    let info = &host.borrow().info;
    Ok(match *part {
        DOC_URL => js_str(current_url(info).as_str()),
        DOC_READY_STATE => js_str(&info.ready_state),
        DOC_CHARSET => js_str(&info.charset),
        DOC_COMPAT_MODE => js_str(if info.quirks { "BackCompat" } else { "CSS1Compat" }),
        // The origin's host; an opaque origin (`data:`, `about:`) has none.
        DOC_DOMAIN => {
            let url = current_url(info);
            js_str(match url.scheme() {
                "http" | "https" => url.host_str().unwrap_or(""),
                _ => "",
            })
        }
        // The serialization of the referrer the document's load
        // determined; empty for none (DOM §3.1.4, HTML §7.5.1 step 14).
        DOC_REFERRER => js_str(info.referrer.as_ref().map_or("", |u| u.as_str())),
        _ => js_str(&info.title),
    })
}

/// `document.domain = ` is deprecated and does nothing here: there is one
/// origin per document and no frames to relax it against.
pub(crate) fn document_set_domain(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::undefined())
}

/// `document.cookie` (HTML §7.9.2): the jar's cookies for the document's
/// URL, `HttpOnly` ones left out. A document whose origin is opaque
/// (`data:`, `about:`) throws a `SecurityError`, as Chrome does
/// ("Cookies are disabled inside 'data:' URLs").
pub(crate) fn document_get_cookie(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    // A document with no browsing context is cookie-averse (HTML §3.1.3).
    if documents::is_other_document(this, context) {
        return Ok(js_str(""));
    }
    let host = host_state(context)?;
    let (url, cookies) = {
        let state = host.borrow();
        (current_url(&state.info), state.cookies.clone())
    };
    let url = cookie_url(url, "read", context)?;
    Ok(js_str(&cookies.map(|c| c.cookie_string(&url)).unwrap_or_default()))
}

pub(crate) fn document_set_cookie(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let value = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    if documents::is_other_document(this, context) {
        return Ok(JsValue::undefined());
    }
    let host = host_state(context)?;
    let (url, cookies) = {
        let state = host.borrow();
        (current_url(&state.info), state.cookies.clone())
    };
    let url = cookie_url(url, "set", context)?;
    if let Some(c) = cookies {
        c.set_cookie(&url, &value);
    }
    Ok(JsValue::undefined())
}

fn cookie_url(url: Url, what: &str, context: &mut Context) -> JsResult<Url> {
    match url.scheme() {
        "http" | "https" => Ok(url),
        scheme => Err(crate::dom::dom_exception(
            "SecurityError",
            &format!("Failed to {what} the 'cookie' property from 'Document': Cookies are disabled inside '{scheme}:' URLs."),
            context,
        )),
    }
}

fn string_list_item(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::null())
}

fn string_list_contains(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::from(false))
}

pub(crate) fn document_set_title(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let title = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    if documents::other_document_set_title(this, &title, context)? {
        return Ok(JsValue::undefined());
    }
    let host = host_state(context)?;
    {
        let mut state = host.borrow_mut();
        state.info.title = title.clone();
        state.requests.push(HostRequest::SetTitle(title.clone()));
    }
    // The `<title>` element's text is replaced here and now (HTML
    // §3.1.5): a later read of the tree sees it, and so does a
    // `MutationObserver`.
    if let Ok(shared) = dom::dom(context) {
        let mut dom = shared.borrow_mut();
        dom.generation += 1;
        dom.doc.set_title(&title);
    }
    observers::drain(context);
    custom::settle(context);
    Ok(JsValue::undefined())
}

pub(crate) fn getter(context: &mut Context, name: &str, f: NativeFunction) -> JsFunction {
    FunctionObjectBuilder::new(context.realm(), f)
        .name(JsString::from(format!("get {name}")))
        .length(0)
        .build()
}

pub(crate) fn setter(context: &mut Context, name: &str, f: NativeFunction) -> JsFunction {
    FunctionObjectBuilder::new(context.realm(), f)
        .name(JsString::from(format!("set {name}")))
        .length(1)
        .build()
}

/// Register `window` (the global object under its usual names),
/// `location`, `navigator` and `document`.
fn register_window(context: &mut Context) -> JsResult<()> {
    let attr = Attribute::ENUMERABLE | Attribute::CONFIGURABLE;
    let fixed = Attribute::ENUMERABLE;

    // location
    let mut init = ObjectInitializer::new(context);
    for (name, part, settable) in [
        ("href", LOC_HREF, Some(NAV_ASSIGN)),
        ("protocol", LOC_PROTOCOL, None),
        ("host", LOC_HOST, None),
        ("hostname", LOC_HOSTNAME, None),
        ("port", LOC_PORT, None),
        ("pathname", LOC_PATHNAME, None),
        ("search", LOC_SEARCH, None),
        ("hash", LOC_HASH, Some(NAV_HASH)),
        ("origin", LOC_ORIGIN, None),
    ] {
        let get = getter(
            init.context(),
            name,
            NativeFunction::from_copy_closure_with_captures(location_get, part),
        );
        let set = settable.map(|what| {
            setter(
                init.context(),
                name,
                NativeFunction::from_copy_closure_with_captures(location_set, what),
            )
        });
        init.accessor(JsString::from(name), Some(get), set, attr);
    }
    init.function(
        NativeFunction::from_copy_closure_with_captures(location_set, NAV_ASSIGN),
        js_string!("assign"),
        1,
    )
    .function(
        NativeFunction::from_copy_closure_with_captures(location_set, NAV_REPLACE),
        js_string!("replace"),
        1,
    )
    .function(
        NativeFunction::from_copy_closure_with_captures(location_set, NAV_RELOAD),
        js_string!("reload"),
        0,
    )
    .function(
        NativeFunction::from_copy_closure_with_captures(location_get, LOC_HREF),
        js_string!("toString"),
        0,
    );
    // No frames yet, so the list of ancestor origins is always empty.
    let ancestor_origins = ObjectInitializer::new(init.context())
        .property(js_string!("length"), 0, fixed)
        .function(NativeFunction::from_fn_ptr(string_list_item), js_string!("item"), 1)
        .function(NativeFunction::from_fn_ptr(string_list_contains), js_string!("contains"), 1)
        .build();
    init.property(js_string!("ancestorOrigins"), ancestor_origins, fixed);
    let location = init.build();

    // navigator
    let user_agent = host_state(context)?.borrow().info.user_agent.clone();
    let platform = if cfg!(target_os = "windows") {
        "Win32"
    } else if cfg!(target_os = "macos") {
        "MacIntel"
    } else {
        "Linux x86_64"
    };
    let languages = JsArray::from_iter([js_str("en-US"), js_str("en")], context);
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let navigator = ObjectInitializer::new(context)
        .property(js_string!("userAgent"), js_str(&user_agent), fixed)
        .property(js_string!("appName"), js_str("Netscape"), fixed)
        .property(js_string!("appVersion"), js_str(&user_agent), fixed)
        .property(js_string!("appCodeName"), js_str("Mozilla"), fixed)
        .property(js_string!("product"), js_str("Gecko"), fixed)
        .property(js_string!("vendor"), js_str(""), fixed)
        .property(js_string!("platform"), js_str(platform), fixed)
        .property(js_string!("language"), js_str("en-US"), fixed)
        .property(js_string!("languages"), languages, fixed)
        .property(js_string!("onLine"), true, fixed)
        .property(js_string!("cookieEnabled"), true, fixed)
        .property(js_string!("webdriver"), false, fixed)
        .property(js_string!("hardwareConcurrency"), threads as i32, fixed)
        .build();

    // These are [Replaceable] in browsers: a page's `var frames` wins.
    let global = context.global_object();
    for name in ["window", "self", "frames", "parent", "top"] {
        context.register_global_property(JsString::from(name), global.clone(), Attribute::all())?;
    }
    context.register_global_property(js_string!("location"), location, fixed)?;
    context.register_global_property(js_string!("navigator"), navigator, attr)?;
    // `document` and the node classes; `Document.prototype` carries the
    // document properties of item 3.1 and reads `location` from the global.
    errors::register_exception(context)?;
    dom::register(context)?;
    custom::register(context)?;
    attrs::register(context)?;
    reflect::register(context)?;
    scripts::register(context)?;
    media::register(context)?;
    fonts::register(context)?;
    urlapi::register(context)?;
    perf::register(context)?;
    cssns::register(context)?;
    crypto::register(context)?;
    sort::register(context)?;
    blob::register(context)?;
    fetch::register(context)?;
    xhr::register(context)?;
    storage::register(context)?;
    history::register(context)?;
    errors::register(context)?;
    messaging::register(context)?;
    window::register(context)?;
    documents::register(context)?;
    focus::register(context)?;
    members::register(context)?;
    traversal::register(context)?;
    platform::register(context)?;
    range::register(context)?;
    mse::register(context)?;
    sheets::register(context)?;
    observers::register(context)?;
    // After `MutationObserver`: a media element watches its children.
    mediael::register(context)?;
    animations::register(context)?;
    Ok(())
}

/// Promises rejected with no handler yet (HTML's "about-to-be-notified
/// rejected promises"): after a microtask checkpoint, those still
/// without one are reported, as Chrome's `Uncaught (in promise)`.
#[derive(Default)]
struct RejectionTracker {
    rejected: RefCell<Vec<boa_engine::JsObject>>,
    /// The promises `unhandledrejection` was fired for and that have no
    /// handler yet (HTML's outstanding rejected promises weak set): each
    /// a `WeakRef` to its promise, so one nobody holds can be collected.
    notified: RefCell<Vec<boa_engine::JsObject>>,
    /// Those of them that got a handler since: `rejectionhandled` is due.
    handled_later: RefCell<Vec<boa_engine::JsObject>>,
    /// The engine's own `WeakRef.prototype.deref`, taken before any
    /// script ran.
    deref: RefCell<Option<boa_engine::JsObject>>,
}

impl boa_engine::context::HostHooks for RejectionTracker {
    fn promise_rejection_tracker(&self, promise: &boa_engine::JsObject<boa_engine::builtins::promise::Promise>, operation: boa_engine::builtins::promise::OperationType, context: &mut Context) {
        let promise = promise.clone().upcast();
        match operation {
            boa_engine::builtins::promise::OperationType::Reject => self.rejected.borrow_mut().push(promise),
            boa_engine::builtins::promise::OperationType::Handle => {
                self.rejected.borrow_mut().retain(|p| !boa_engine::JsObject::equals(p, &promise));
                if self.drop_notified(&promise, context) {
                    self.handled_later.borrow_mut().push(promise);
                }
            }
        }
    }
}

impl RejectionTracker {
    /// A weak reference to `promise`, for the notified list.
    fn weak(&self, promise: &boa_engine::JsObject, context: &mut Context) -> Option<boa_engine::JsObject> {
        let constructor = context.intrinsics().constructors().weak_ref().constructor();
        constructor.construct(&[promise.clone().into()], None, context).ok()
    }

    /// The promise a notified entry still refers to.
    fn target(&self, weak: &boa_engine::JsObject, context: &mut Context) -> Option<boa_engine::JsObject> {
        let deref = self.deref.borrow().clone()?;
        deref.call(&weak.clone().into(), &[], context).ok()?.as_object()
    }

    /// Take `promise` out of the notified list, with every entry whose
    /// promise is gone. Returns whether it was there.
    fn drop_notified(&self, promise: &boa_engine::JsObject, context: &mut Context) -> bool {
        let entries = std::mem::take(&mut *self.notified.borrow_mut());
        let mut found = false;
        let mut kept = Vec::with_capacity(entries.len());
        for weak in entries {
            match self.target(&weak, context) {
                Some(p) if boa_engine::JsObject::equals(&p, promise) => found = true,
                Some(_) => kept.push(weak),
                None => {}
            }
        }
        self.notified.borrow_mut().extend(kept);
        found
    }

    /// A rejection the host reports itself (a module's evaluation).
    fn forget(&self, promise: &boa_engine::JsObject, context: &mut Context) {
        self.drop_notified(promise, context);
        self.handled_later.borrow_mut().retain(|p| !boa_engine::JsObject::equals(p, promise));
        self.rejected.borrow_mut().retain(|p| !boa_engine::JsObject::equals(p, promise));
    }
}

/// A document's script context and its queues.
pub struct ScriptHost {
    context: Context,
    executor: Rc<WebExecutor>,
    rejections: Rc<RejectionTracker>,
    frames: SharedFrames,
    console: Rc<RefCell<Vec<ConsoleLine>>>,
    modules: Rc<ModuleMap>,
    host: SharedHost,
    dom: SharedDom,
}

impl std::fmt::Debug for ScriptHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptHost")
            .field("timers", &self.executor.timers.borrow().len())
            .field("frames", &self.frames.borrow().pending.len())
            .field("modules", &self.modules)
            .finish()
    }
}

impl ScriptHost {
    /// A fresh context with the queue and the host functions registered.
    /// `base` is the document's URL: `location`, and what module
    /// specifiers in inline scripts resolve against. `user_agent` is what
    /// `navigator.userAgent` reports.
    pub fn new(base: Option<Url>, user_agent: &str) -> Result<Self, String> {
        let executor = Rc::new(WebExecutor::default());
        let rejections = Rc::new(RejectionTracker::default());
        let modules = Rc::new(ModuleMap {
            base: base.clone(),
            executor: executor.clone(),
            rejections: rejections.clone(),
            ..ModuleMap::default()
        });
        *executor.imports.borrow_mut() = Rc::downgrade(&modules);
        let host: SharedHost = Rc::new(RefCell::new(HostState {
            info: DocumentInfo {
                url: base,
                title: String::new(),
                ready_state: "loading".to_owned(),
                user_agent: user_agent.to_owned(),
                charset: "UTF-8".to_owned(),
                quirks: false,
                referrer: None,
            },
            requests: Vec::new(),
            cookies: None,
            navigation_rate: Rc::new(NavigationRateLimit::default()),
        }));
        let mut context = ContextBuilder::new()
            .host_hooks(rejections.clone())
            .job_executor(executor.clone())
            .module_loader(modules.clone())
            .build()
            .map_err(|e| e.to_string())?;
        // How deep calls may nest: as in browsers (about ten thousand)
        // on a thread whose stack was made for it (`DEEP_STACK_BYTES`,
        // `allow_deep_recursion`); the engine's own small limit
        // elsewhere, where the stack is a thread's default.
        if DEEP_RECURSION.with(Cell::get) {
            let limits = context.runtime_limits_mut();
            limits.set_recursion_limit(DEEP_RECURSION_LIMIT);
            limits.set_stack_size_limit(DEEP_VALUE_STACK_LIMIT);
        }
        let console = Rc::new(RefCell::new(Vec::new()));
        let collector = Collector {
            lines: console.clone(),
        };
        boa_runtime::register(
            (ConsoleExtension(collector), TimeoutExtension, MicrotaskExtension),
            None,
            &mut context,
        )
        .map_err(|e| e.to_string())?;
        log_errors_with_stacks(&mut context).map_err(|e| e.to_string())?;
        let frames: SharedFrames = Rc::new(RefCell::new(Frames::default()));
        let dom: SharedDom = Rc::new(RefCell::new(Dom::default()));
        context.insert_data(frames.clone());
        context.insert_data(modules.clone());
        context.insert_data(host.clone());
        context.insert_data(dom.clone());
        *rejections.deref.borrow_mut() = context
            .intrinsics()
            .constructors()
            .weak_ref()
            .prototype()
            .get(js_string!("deref"), &mut context)
            .ok()
            .and_then(|f| f.as_object());
        register_window(&mut context).map_err(|e| e.to_string())?;
        context
            .register_global_builtin_callable(
                js_string!("requestAnimationFrame"),
                1,
                NativeFunction::from_fn_ptr(request_animation_frame),
            )
            .map_err(|e| e.to_string())?;
        context
            .register_global_builtin_callable(
                js_string!("cancelAnimationFrame"),
                1,
                NativeFunction::from_fn_ptr(cancel_animation_frame),
            )
            .map_err(|e| e.to_string())?;
        Ok(Self {
            context,
            executor,
            rejections,
            frames,
            console,
            modules,
            host,
            dom,
        })
    }

    /// Give the bindings the document to read and write. Call before
    /// anything that runs script and `reclaim_document` after; a host
    /// serves one document for its whole life (node wrappers are cached
    /// by `NodeId`), so always lend the same one. `parsing` says the
    /// parser is still building it: nodes it may hold open are then
    /// detached rather than freed when a script removes them.
    pub fn lend_document(&mut self, doc: Document, parsing: bool, states: browser_style::ElementStates) {
        {
            let mut dom = self.dom.borrow_mut();
            dom.lend(doc, parsing, states);
            dom.css.synced = None;
        }
        // What the parser (or the tab) changed while the document was
        // away: records for the observers, delivered at this task's
        // microtask checkpoint.
        observers::drain(&mut self.context);
    }

    /// Deliver the mutation records of what changed outside script (the
    /// parser's insertions, the tab's own changes): the observers'
    /// callbacks run now, as at the microtask checkpoint that follows the
    /// parser's work and precedes the next script. The document and the
    /// view must be lent.
    pub fn deliver_mutations(&mut self) {
        // What the parser inserted while a custom element definition
        // exists: those elements are upgraded, or told they are connected.
        custom::settle(&mut self.context);
        if custom::take_ran(&mut self.context) {
            self.microtask_checkpoint();
        }
        observers::drain(&mut self.context);
        let pending = self
            .context
            .get_data::<observers::SharedObservers>()
            .is_some_and(|s| s.borrow().microtask_queued);
        if pending {
            self.microtask_checkpoint();
        }
    }

    // ----- the network (fetch and XMLHttpRequest) -----

    /// What scripts asked of the network since the last call.
    pub fn take_net_ops(&mut self) -> Vec<NetOp> {
        fetch::net(&mut self.context).map(|n| std::mem::take(&mut n.borrow_mut().ops)).unwrap_or_default()
    }

    /// Give synchronous `XMLHttpRequest`s the tab's blocking fetch.
    pub fn set_sync_net(&mut self, sync: Rc<dyn SyncNet>) {
        if let Ok(net) = fetch::net(&mut self.context) {
            net.borrow_mut().sync = Some(sync);
        }
    }

    fn net_event(&mut self, id: u64, event: fetch::NetEvent) {
        if let Err(err) = fetch::deliver(id, event, &mut self.context) {
            self.report_uncaught(&err);
        }
        self.microtask_checkpoint();
    }

    /// A request's response head arrived (a task). The document must be
    /// lent, as for every call below that runs script.
    pub fn net_response(&mut self, id: u64, head: NetResponseHead) {
        self.net_event(id, fetch::NetEvent::Response(head));
    }

    /// More of a response's body arrived.
    pub fn net_data(&mut self, id: u64, bytes: Vec<u8>) {
        self.net_event(id, fetch::NetEvent::Data(bytes));
    }

    /// A response's body is complete.
    pub fn net_done(&mut self, id: u64) {
        self.net_event(id, fetch::NetEvent::Done);
    }

    /// A request failed: before its head (the fetch rejects) or in its
    /// body (what waits for the body rejects).
    pub fn net_failed(&mut self, id: u64, failure: NetFailure) {
        self.net_event(id, fetch::NetEvent::Failed(failure));
    }

    // ----- storage -----

    /// Give `localStorage` and `sessionStorage` the areas of the
    /// document's origin; without them (an opaque origin) the two
    /// attributes throw a `SecurityError`.
    pub fn set_storage_access(&mut self, access: Rc<dyn StorageAccess>) {
        if let Some(shared) = self.context.get_data::<storage::SharedStorage>().cloned() {
            shared.borrow_mut().access = Some(access);
        }
    }

    /// Another document of the origin changed a storage area: fire
    /// `storage` at `window` as a task. `key` is none for `clear()`.
    pub fn fire_storage_event(&mut self, area: StorageArea, key: Option<&[u16]>, old: Option<&[u16]>, new: Option<&[u16]>, url: &str) {
        if let Err(err) = storage::fire_storage_event(area, key, old, new, url, &mut self.context) {
            self.report_uncaught(&err);
        }
        self.microtask_checkpoint();
    }

    // ----- session history -----

    /// Where the document stands in the tab's session history: its
    /// entry's index, the number of entries, the entry's state and scroll
    /// restoration mode.
    pub fn set_history(&mut self, index: usize, length: usize, state: Option<SerializedState>, manual_scroll: bool) {
        history::set_entry(index, length, state, manual_scroll, &mut self.context);
    }

    /// A traversal (or a fragment navigation) reached an entry of this
    /// document: `history.state` becomes its state and `popstate` fires
    /// at `window`, as a task.
    pub fn fire_popstate(&mut self, state: Option<SerializedState>) {
        if let Err(err) = history::fire_popstate(state, &mut self.context) {
            self.report_uncaught(&err);
        }
        self.microtask_checkpoint();
    }

    /// The document's URL changed in its fragment: `hashchange` at
    /// `window`, as a task.
    pub fn fire_hashchange(&mut self, old: &Url, new: &Url) {
        if let Err(err) = history::fire_hashchange(old, new, &mut self.context) {
            self.report_uncaught(&err);
        }
        self.microtask_checkpoint();
    }

    // ----- intersection observers -----

    /// Whether an `IntersectionObserver` has targets.
    pub fn has_intersection_observers(&mut self) -> bool {
        observers::has_intersection_observers(&mut self.context)
    }

    /// Whether a target was observed since the last update, so one is due
    /// even when nothing was laid out.
    pub fn intersection_observers_dirty(&mut self) -> bool {
        self.context
            .get_data::<observers::SharedObservers>()
            .is_some_and(|s| s.borrow().intersection_dirty)
    }

    /// The "update intersection observations" step of updating the
    /// rendering, then the observers' callbacks, each a task. `time_ms`
    /// is the time since the document started. The document and the view
    /// must be lent. Returns whether a callback ran.
    pub fn update_intersection_observers(&mut self, time_ms: f64) -> bool {
        if let Err(err) = observers::update_intersections(time_ms, &mut self.context) {
            self.report_uncaught(&err);
        }
        let ids = observers::intersection_observers_to_notify(&mut self.context);
        let ran = !ids.is_empty();
        for id in ids {
            if let Err(err) = observers::notify_intersection_observer(id, &mut self.context) {
                self.report_uncaught(&err);
            }
            self.microtask_checkpoint();
        }
        ran
    }

    /// Whether a `ResizeObserver` has observations.
    pub fn has_resize_observers(&mut self) -> bool {
        observers::has_resize_observers(&mut self.context)
    }

    /// Whether `observe()` was called on a `ResizeObserver` since the
    /// last step: the new observation is due whatever the layout did.
    pub fn resize_observers_dirty(&mut self) -> bool {
        self.context
            .get_data::<observers::SharedObservers>()
            .is_some_and(|s| s.borrow().resize_dirty)
    }

    /// One round of the resize observer loop of "update the rendering":
    /// gather the observations of targets deeper than `depth` whose box
    /// changed size, and deliver them, each observer's callback followed
    /// by a microtask checkpoint. Returns the depth of the shallowest
    /// target delivered to (the next round's `depth`), or none when
    /// nothing was active: the loop is over, and `resize_loop_ended`
    /// says how. The document and the view must be lent.
    pub fn update_resize_observers(&mut self, depth: u32) -> Option<u32> {
        let ids = match observers::gather_resize_observations(depth, &mut self.context) {
            Ok(ids) => ids,
            Err(err) => {
                self.report_uncaught(&err);
                return None;
            }
        };
        if ids.is_empty() {
            return None;
        }
        let mut shallowest = u32::MAX;
        for id in ids {
            match observers::notify_resize_observer(id, &mut self.context) {
                Ok((reached, thrown)) => {
                    if let Some(reached) = reached {
                        shallowest = shallowest.min(reached);
                    }
                    if let Some(err) = thrown {
                        self.report_uncaught(&err);
                    }
                }
                Err(err) => self.report_uncaught(&err),
            }
            self.microtask_checkpoint();
        }
        Some(shallowest)
    }

    /// The resize observer loop ended. When observations were left
    /// undelivered (their targets were not deeper than the depth the
    /// loop had reached), Resize Observer's "deliver resize loop error"
    /// reports it, and true is returned: they are due at the next
    /// frame. The report goes where every uncaught error goes: the
    /// console now, the window's `error` event with it once roadmap 19d
    /// builds that for all of them.
    pub fn resize_loop_ended(&mut self) -> bool {
        if !observers::has_skipped_resize_observations(&mut self.context) {
            return false;
        }
        self.report_error("ResizeObserver loop completed with undelivered notifications.".to_owned());
        true
    }
    /// Take the lent document back; the bindings keep an empty one.
    pub fn reclaim_document(&mut self) -> Document {
        self.dom.borrow_mut().reclaim()
    }

    /// Lend the layout machinery and the viewport with the document
    /// (`View`): geometry reads use them, recomputing style and layout
    /// when the script changed the tree. Take it back with
    /// `reclaim_view` after the script.
    pub fn lend_view(&mut self, view: View) {
        let mut dom = self.dom.borrow_mut();
        dom.view = Some(view);
        dom.css.synced = None;
    }

    pub fn reclaim_view(&mut self) -> Option<View> {
        // The rules scripts changed go back with the sheets.
        if let Err(err) = sheets::flush(&mut self.context) {
            self.report_uncaught(&err);
        }
        self.dom.borrow_mut().view.take()
    }

    /// The arena generation: bumped by every change a script makes to
    /// the document, so the tab can tell whether a layout the script
    /// forced is still current.
    pub fn generation(&self) -> u64 {
        self.dom.borrow().generation
    }

    /// The viewport changed: fire `change` on every `MediaQueryList`
    /// whose answer flipped. The document and view must be lent.
    pub fn report_media_changes(&mut self) {
        if let Err(err) = view::report_media_changes(&mut self.context) {
            self.report_uncaught(&err);
        }
        self.microtask_checkpoint();
    }

    /// `visualViewport` as an event target, for `resize` and `scroll`.
    pub fn visual_viewport(&self) -> Option<EventTargetRef> {
        self.dom.borrow().visual_viewport.map(EventTargetRef::Plain)
    }

    /// Whether a script changed the connected tree (structure, text or
    /// attributes) since the last call: the tab restyles and lays out
    /// again, and drops node references the change may have invalidated.
    pub fn take_dom_mutated(&mut self) -> bool {
        self.dom.borrow_mut().take_mutated()
    }

    /// What the scripts changed since the last call, in order (attribute
    /// changes with their old values, other tree changes), for a restyle
    /// of only what they reach.
    pub fn take_dom_changes(&mut self) -> Vec<DomChange> {
        self.dom.borrow_mut().take_changes()
    }

    /// Dispatch a trusted event of `kind` at `target` as a task (a
    /// microtask checkpoint follows). Returns whether the default action
    /// may proceed: false when a listener called `preventDefault` on a
    /// cancelable event. The document must be lent.
    pub fn fire_event(&mut self, target: EventTargetRef, kind: &str, bubbles: bool, cancelable: bool) -> bool {
        self.fire_ui_event(
            target,
            kind,
            UiEventInit {
                bubbles,
                cancelable,
                ..UiEventInit::default()
            },
        )
    }

    /// `fire_event` for the user's input: `init` chooses the event's
    /// class (`MouseEvent`, `KeyboardEvent`, ...) and carries its fields.
    pub fn fire_ui_event(&mut self, target: EventTargetRef, kind: &str, init: UiEventInit) -> bool {
        let result = events::new_event(kind, init, &mut self.context)
            .and_then(|event| events::dispatch(&event, target, None, &mut self.context));
        let proceed = match result {
            Ok(proceed) => proceed,
            Err(err) => {
                self.report_uncaught(&err);
                true
            }
        };
        self.microtask_checkpoint();
        proceed
    }

    /// Submit `form` from `submitter` (a submit button the user activated,
    /// or `None` for implicit submission with no default button) as a
    /// task: its `submit` event, entry list and `formdata` event, and the
    /// planned navigation (`HostRequest::Submit`). `coordinate` is an image
    /// button's selected coordinate. The document must be lent.
    pub fn submit_form(&mut self, form: NodeId, submitter: Option<NodeId>, coordinate: Option<(i32, i32)>) {
        if let Err(err) = forms::submit_form(form, submitter, false, coordinate, &mut self.context) {
            self.report_uncaught(&err);
        }
        self.dom.borrow_mut().note_controls_changed();
        self.microtask_checkpoint();
    }

    /// Reset `form` as the user asked (a reset button): its `reset` event,
    /// then the reset algorithms. The document must be lent.
    pub fn reset_form(&mut self, form: NodeId) {
        if let Err(err) = forms::reset_form(form, &mut self.context) {
            self.report_uncaught(&err);
        }
        self.dom.borrow_mut().note_controls_changed();
        self.microtask_checkpoint();
    }

    /// Whether any target has a listener or `on<type>` handler property
    /// for `kind`. Content attributes are not counted (they compile on
    /// first dispatch); the tab checks the target's ancestors for those.
    /// Lets the tab skip the dispatch of a mouse move nobody listens to.
    pub fn has_listeners(&self, kind: &str) -> bool {
        self.dom.borrow().events.has_listeners(kind)
    }

    /// The mouse buttons held, for `setPointerCapture` (which needs an
    /// active pointer).
    pub fn set_pointer_buttons(&mut self, buttons: u16) {
        self.dom.borrow_mut().pointer_buttons = buttons;
    }

    /// The element a script asked to capture the mouse (pending until
    /// the tab makes it active before the next pointer event).
    pub fn pointer_capture(&self) -> Option<NodeId> {
        self.dom.borrow().pointer_capture
    }

    /// Drop a pointer capture: the implicit release on `pointerup`.
    pub fn clear_pointer_capture(&mut self) {
        self.dom.borrow_mut().pointer_capture = None;
    }

    /// Keep what `location` and `document` report current. `charset` is
    /// the encoding's standard name; `quirks` whether the parser put the
    /// document in quirks mode.
    /// Give `document.cookie` the browser's jar.
    pub fn set_cookie_access(&mut self, access: Rc<dyn CookieAccess>) {
        self.host.borrow_mut().cookies = Some(access);
    }

    /// The document's time origin: `performance.now()` counts from it, as
    /// the animation frame timestamps the tab passes do.
    pub fn set_time_origin(&mut self, origin: std::time::Instant) {
        perf::set_time_origin(origin, &mut self.context);
    }

    /// The tab's History and Location rate limit, shared by its documents.
    pub fn set_navigation_rate_limit(&mut self, limit: Rc<NavigationRateLimit>) {
        self.host.borrow_mut().navigation_rate = limit;
    }

    /// The document's referrer (`document.referrer`), set once its load
    /// committed.
    pub fn set_document_referrer(&mut self, referrer: Option<Url>) {
        self.host.borrow_mut().info.referrer = referrer;
    }

    pub fn set_document_info(&mut self, url: Option<Url>, title: String, ready_state: &str, charset: &str, quirks: bool) {
        let mut state = self.host.borrow_mut();
        state.info.url = url;
        state.info.title = title;
        state.info.ready_state = ready_state.to_owned();
        state.info.charset = charset.to_owned();
        state.info.quirks = quirks;
    }

    /// Which `<script>` element the classic script about to run is
    /// (`document.currentScript`), or none once it has run.
    pub fn set_current_script(&mut self, element: Option<NodeId>) {
        self.dom.borrow_mut().current_script = element;
    }

    /// What scripts asked of the document or tab since the last call.
    pub fn take_requests(&mut self) -> Vec<HostRequest> {
        std::mem::take(&mut self.host.borrow_mut().requests)
    }

    /// The tab's font loading, for `document.fonts` (`fonts.rs`): the
    /// document's `@font-face` rules in order (by the tab's key for each),
    /// the load state of faces, and whether the document's layout has
    /// settled with no font fetch pending (`ready` may resolve). Settles
    /// `loaded` promises and fires the set's events as a task. The
    /// document must be lent.
    pub fn sync_fonts(
        &mut self,
        css: &[(usize, std::sync::Arc<browser_style::fontface::FontFaceRule>)],
        statuses: &[(FaceRef, FontLoadStatus)],
        settled: bool,
    ) {
        if let Err(err) = fonts::sync(css, statuses, settled, &mut self.context) {
            self.report_uncaught(&err);
        }
        self.microtask_checkpoint();
    }

    /// What scripts asked of font loading since the last call.
    pub fn take_font_requests(&mut self) -> Vec<FontRequest> {
        fonts::take_requests(&mut self.context)
    }

    /// The faces scripts made (not errored), in or out of `document.fonts`.
    pub fn script_faces(&mut self) -> Vec<ScriptFace> {
        fonts::script_faces(&mut self.context)
    }

    /// Run a classic script as a task: evaluate it, then a microtask
    /// checkpoint. An uncaught error goes to the console. It counts as
    /// an inline script of the document, with no `referrerpolicy`.
    pub fn run_script(&mut self, source: &str) {
        let base = self.document_base_url();
        self.eval_classic(source, None, base, browser_ipc_types::ReferrerPolicy::Empty);
    }

    /// The document base URL now (the document's URL before one exists).
    fn document_base_url(&mut self) -> Option<Url> {
        crate::dom::dom(&mut self.context).ok().and_then(|d| d.borrow().doc.base_url.clone()).or_else(|| self.modules.base.clone())
    }

    /// Run an inline classic script whose base URL is `base` (its
    /// document's base URL when it was prepared) and whose element's
    /// `referrerpolicy` is `policy`, which a dynamic `import()` from it
    /// inherits.
    pub fn run_inline_script(&mut self, source: &str, base: &Url, policy: browser_ipc_types::ReferrerPolicy) {
        // Named by the document's address in errors and stacks, as
        // Chrome shows inline scripts (lines count from the script).
        let name = current_url(&self.host.borrow().info);
        self.eval_classic(source, Some(&name), Some(base.clone()), policy);
    }

    /// `run_script` for an external script: its URL names it in errors
    /// and is its base URL; `policy` is the element's `referrerpolicy`,
    /// which a dynamic `import()` from the script inherits.
    pub fn run_script_from(&mut self, source: &str, url: Option<&Url>, policy: browser_ipc_types::ReferrerPolicy) {
        let base = url.cloned().or_else(|| self.document_base_url());
        self.eval_classic(source, url, base, policy);
    }

    /// Parse and run a classic script, keeping its base URL and policy by
    /// its code block for the imports it may make later
    /// (`ModuleMap::classic`).
    fn eval_classic(&mut self, source: &str, path: Option<&Url>, base: Option<Url>, policy: browser_ipc_types::ReferrerPolicy) {
        let src = Source::from_bytes(source.as_bytes());
        let src = match path {
            Some(url) => src.with_path(Path::new(url.as_str())),
            None => src,
        };
        let result = Script::parse(src, None, &mut self.context).and_then(|script| {
            if let Some(base) = base {
                let code = script.codeblock(&mut self.context)?;
                self.modules.classic.borrow_mut().push(ClassicScript {
                    _script: script.clone(),
                    code,
                    base,
                    policy,
                });
            }
            script.evaluate(&mut self.context)
        });
        if let Err(err) = result {
            self.report_uncaught(&err);
        }
        self.microtask_checkpoint();
    }

    /// Parse an inline module script whose base URL is `base` and whose
    /// element's `referrerpolicy` is `policy`: its imports, at load and
    /// later (`import()`), inherit the policy and have `base` as
    /// referrer.
    pub fn parse_inline_module(&mut self, source: &str, base: &Url, policy: browser_ipc_types::ReferrerPolicy) -> Result<ModuleScript, String> {
        let script = self.parse_module(source, base, false, policy)?;
        self.modules.inline_modules.borrow_mut().insert(script.module.clone(), (base.clone(), policy));
        Ok(script)
    }
    // ----- modules -----

    /// Parse a module script. `url` is the module's own URL, which its
    /// relative imports resolve against; an external module is
    /// `register`ed in the map under it so other modules can import it,
    /// an inline one (whose URL is the document's) is not. A syntax error
    /// is returned as its message.
    /// `policy` is the script element's `referrerpolicy` (its fetch
    /// options'), which the graph's imports inherit.
    pub fn parse_module(&mut self, source: &str, url: &Url, register: bool, policy: browser_ipc_types::ReferrerPolicy) -> Result<ModuleScript, String> {
        let src = Source::from_bytes(source.as_bytes()).with_path(Path::new(url.as_str()));
        let module = Module::parse(src, None, &mut self.context).map_err(|e| e.to_string())?;
        if register {
            self.modules.modules.borrow_mut().insert(url.clone(), module.clone());
            self.modules.policies.borrow_mut().insert(url.clone(), policy);
        }
        Ok(ModuleScript {
            module,
            url: url.clone(),
            ready: false,
        })
    }

    /// A module the tab fetched for the map (asked for by `poll_module`
    /// or `take_module_requests`): its source text, or why it could not
    /// be had. A URL already answered is left alone.
    pub fn module_fetched(&mut self, url: Url, result: Result<String, String>) {
        if self.modules.modules.borrow().contains_key(&url) || self.modules.failed.borrow().contains_key(&url) {
            return;
        }
        self.modules.generation.set(self.modules.generation.get() + 1);
        match result {
            Ok(text) => {
                let src = Source::from_bytes(text.as_bytes()).with_path(Path::new(url.as_str()));
                match Module::parse(src, None, &mut self.context) {
                    Ok(module) => {
                        self.modules.modules.borrow_mut().insert(url, module);
                    }
                    Err(e) => {
                        // Every importer gets this one `SyntaxError`
                        // (HTML's "error to rethrow"); its message names
                        // the module.
                        let text = e.to_string();
                        let message = format!("{} (in {url})", text.strip_prefix("SyntaxError: ").unwrap_or(&text));
                        let error = JsNativeError::syntax().with_message(message).into_opaque(&mut self.context);
                        self.modules.failed.borrow_mut().insert(url, Failure::Parse(error.into()));
                    }
                }
            }
            Err(why) => {
                self.modules.failed.borrow_mut().insert(url, Failure::Fetch(why));
            }
        }
    }

    /// The map was answered (`module_fetched`): settle the `import()`
    /// calls that waited for it, as a task. The document must be lent;
    /// modules run here. What they ask for next is in
    /// `take_module_requests`.
    pub fn poll_imports(&mut self) {
        if self.modules.waiters.borrow().is_empty() {
            return;
        }
        self.microtask_checkpoint();
    }

    /// Whether an `import()` is waiting for a module to be fetched.
    pub fn has_waiting_imports(&self) -> bool {
        !self.modules.waiters.borrow().is_empty()
    }

    /// Module URLs that imports asked for and the map does not have, since
    /// the last call: the tab fetches them and answers with
    /// `module_fetched`. `poll_module` takes its own; this catches the
    /// rest: what a dynamic `import()` waits for (`poll_imports` after
    /// the answer).
    pub fn take_module_requests(&mut self) -> Vec<ModuleFetch> {
        let mut seen = HashSet::new();
        std::mem::take(&mut *self.modules.missing.borrow_mut())
            .into_iter()
            .filter(|m| seen.insert(m.url.clone()))
            .collect()
    }

    /// One round of loading the module's graph. Ready when every import,
    /// transitively, is in the map; otherwise the URLs to fetch before the
    /// next round, or why it failed.
    pub fn poll_module(&mut self, script: &mut ModuleScript) -> ModuleProgress {
        if script.ready {
            return ModuleProgress::Ready;
        }
        let round = self.modules.load_graph(&script.module, &mut self.context);
        self.microtask_checkpoint();
        match round {
            GraphLoad::Ready => {
                script.ready = true;
                // A module of the map (not an inline one, which shares
                // the document's URL) is importable at once from now on.
                if self.modules.modules.borrow().get(&script.url) == Some(&script.module) {
                    self.modules.loaded.borrow_mut().insert(script.url.clone());
                }
                ModuleProgress::Ready
            }
            GraphLoad::Fetch(missing) => ModuleProgress::Fetch(missing),
            GraphLoad::Failed(error) => ModuleProgress::Failed(error.to_string()),
        }
    }

    /// Link and evaluate a ready module as a task. Errors, including a
    /// rejected evaluation (a throw at the top level), go to the console.
    pub fn run_module(&mut self, script: ModuleScript) {
        if !script.ready {
            self.report_error(format!("module {} ran before its graph loaded", script.url));
            return;
        }
        if let Err(err) = script.module.link(&mut self.context) {
            self.report_uncaught(&err);
            self.microtask_checkpoint();
            return;
        }
        match script.module.evaluate(&mut self.context) {
            Err(err) => self.report_uncaught(&err),
            Ok(promise) => {
                // Its rejection is reported here as an uncaught error, not
                // again as an unhandled rejection.
                self.handled_by_host(&promise);
                self.microtask_checkpoint();
                if let PromiseState::Rejected(reason) = promise.state() {
                    self.report_uncaught(&JsError::from_opaque(reason));
                }
            }
        }
        self.microtask_checkpoint();
    }

    /// Put an error line on the console, for failures the tab sees (a
    /// script that did not load, for instance).
    pub fn report_error(&mut self, text: String) {
        self.console.borrow_mut().push(ConsoleLine {
            level: ConsoleLevel::Error,
            text,
            source: None,
        });
    }

    /// Evaluate an expression and render the result as a string, for
    /// tests and tools. Runs a checkpoint afterwards like any task.
    pub fn eval_to_string(&mut self, source: &str) -> Result<String, String> {
        let result = self.context.eval(Source::from_bytes(source.as_bytes()));
        let out = match result {
            Ok(value) => value.display().to_string(),
            Err(err) => return Err(err.to_string()),
        };
        self.microtask_checkpoint();
        Ok(out)
    }

    /// Run promise jobs until none are left.
    pub fn microtask_checkpoint(&mut self) {
        loop {
            self.executor.checkpoint(&mut self.context);
            self.collect_job_errors();
            // The rejection events' listeners ran: their microtasks next.
            if !self.report_unhandled_rejections() {
                break;
            }
        }
    }

    /// A promise whose outcome the host reads itself: never reported as
    /// an unhandled rejection.
    fn handled_by_host(&mut self, promise: &boa_engine::object::builtins::JsPromise) {
        let ignore = FunctionObjectBuilder::new(self.context.realm(), NativeFunction::from_fn_ptr(|_, _, _| Ok(JsValue::undefined()))).build();
        let _ = promise.catch(ignore, &mut self.context);
        self.rejections.forget(&boa_engine::JsObject::from(promise.clone()), &mut self.context);
    }

    /// The promises rejected with no handler by the end of a checkpoint.
    /// `unhandledrejection` is fired at `window` for each, and it is
    /// logged unless a listener cancelled the event; `rejectionhandled`
    /// for those that got a handler after that. Returns whether an event
    /// was fired.
    fn report_unhandled_rejections(&mut self) -> bool {
        let rejected = std::mem::take(&mut *self.rejections.rejected.borrow_mut());
        let handled = std::mem::take(&mut *self.rejections.handled_later.borrow_mut());
        let fired = !rejected.is_empty() || !handled.is_empty();
        for promise in rejected {
            let Ok(p) = boa_engine::object::builtins::JsPromise::from_object(promise.clone()) else { continue };
            if let PromiseState::Rejected(reason) = p.state() {
                if let Some(weak) = self.rejections.weak(&promise, &mut self.context) {
                    self.rejections.notified.borrow_mut().push(weak);
                }
                if errors::fire_rejection_event("unhandledrejection", &promise, &reason, &mut self.context) {
                    continue;
                }
                let (text, source) = uncaught_text("Uncaught (in promise)", &JsError::from_opaque(reason), &mut self.context);
                self.console.borrow_mut().push(ConsoleLine { level: ConsoleLevel::Error, text, source });
            }
        }
        for promise in handled {
            let Ok(p) = boa_engine::object::builtins::JsPromise::from_object(promise.clone()) else { continue };
            if let PromiseState::Rejected(reason) = p.state() {
                errors::fire_rejection_event("rejectionhandled", &promise, &reason, &mut self.context);
            }
        }
        fired
    }

    /// When the earliest timer is due, if any; now when an idle callback
    /// waits for the event loop to have nothing else due.
    pub fn next_wake(&self) -> Option<Instant> {
        let timer = self.executor.next_timer();
        if window::idle_waiting(&self.context) {
            let now = Instant::now();
            return Some(timer.map_or(now, |t| t.min(now)));
        }
        timer
    }

    /// Run the timers due at `now`, then, with none due any more, an
    /// idle period (Idle Callbacks §5): the idle callbacks requested so
    /// far, until the period's deadline (50 ms, the next timer or the
    /// next frame, whichever is first). Returns whether anything ran.
    pub fn run_timers(&mut self, now: Instant) -> bool {
        let ran = self.executor.run_due_timers(&mut self.context, now);
        // What the timers rejected or handled: the rejection events.
        self.microtask_checkpoint();
        let mut idle = false;
        if window::idle_waiting(&self.context) {
            let start = Instant::now();
            let mut deadline = start + window::IDLE_PERIOD;
            if let Some(next) = self.executor.next_timer() {
                deadline = deadline.min(next);
            }
            if self.has_frame_callbacks() {
                deadline = deadline.min(start + Duration::from_millis(16));
            }
            window::start_idle_period(&self.context);
            while Instant::now() < deadline && window::run_idle_callback(deadline, &mut self.context) {
                idle = true;
                self.microtask_checkpoint();
            }
        }
        ran > 0 || idle
    }

    /// `window.name`, which the tab carries to the next document of the
    /// same origin.
    pub fn window_name(&self) -> String {
        window::window_name(&self.context)
    }

    pub fn set_window_name(&mut self, name: String) {
        window::set_window_name(&self.context, name);
    }

    /// The document's origin.
    pub fn origin(&self) -> url::Origin {
        current_url(&self.host.borrow().info).origin()
    }

    /// Tell the bindings where focus is before a task: the focused
    /// element, whether it is a text control the user edited since it got
    /// focus (`change` is due when a script takes focus away), and
    /// whether the tab's window has the system focus.
    pub fn set_focus_state(&mut self, focus: Option<NodeId>, edited: bool, window: bool) {
        focus::set_state(&self.context, focus, edited, window);
    }

    /// Where a script's `focus()` or `blur()` left focus, if one moved it
    /// since the last call. The events were fired; the tab adopts the
    /// state.
    pub fn take_focus_change(&mut self) -> Option<FocusChange> {
        focus::take_change(&self.context)
    }

    /// Tell the bindings the focused text control's selection before a
    /// task: the control, the anchor and the caret, as byte offsets into
    /// its text.
    pub fn set_text_selection(&mut self, selection: Option<(NodeId, usize, usize)>) {
        members::set_tab_selection(&self.context, selection);
    }

    /// The selection a script set in a text control since the last call
    /// (`setSelectionRange`, `select()`, a new `value`, ...).
    pub fn take_text_selection(&mut self) -> Option<TextSelection> {
        members::take_selection_change(&self.context)
    }

    /// The selection a script left in `node`, whose text is `text`: what
    /// the control shows when it gets focus.
    pub fn stored_text_selection(&self, node: NodeId, text: &str) -> Option<TextSelection> {
        members::stored_selection(&self.context, node, text)
    }

    /// Whether a frame should be scheduled: something asked for one.
    pub fn has_frame_callbacks(&self) -> bool {
        !self.frames.borrow().pending.is_empty()
            || self.context.get_data::<animations::SharedAnimations>().is_some_and(|a| a.needs_frame.get())
            || mse::wants_frames(&self.context)
    }

    /// True when the request `id` is a media element's for its media
    /// resource: its response goes to `media_response` and the three
    /// after it, not to a script.
    pub fn is_media_request(&self, id: u64) -> bool {
        mse::is_media_request(&self.context, id)
    }

    /// The head of the response to a media element's request. No script
    /// runs; `media_settle` tells the element what came of it.
    pub fn media_response(&mut self, id: u64, head: &NetResponseHead) {
        mse::media_event(&mut self.context, id, mse::MediaEvent::Response(head));
    }

    /// More of the body of the response to a media element's request.
    /// True when the element has something to hear (`media_settle`).
    pub fn media_data(&mut self, id: u64, bytes: &[u8]) -> bool {
        mse::media_event(&mut self.context, id, mse::MediaEvent::Data(bytes))
    }

    /// The body of the response to a media element's request ended.
    pub fn media_done(&mut self, id: u64) {
        mse::media_event(&mut self.context, id, mse::MediaEvent::Done);
    }

    /// A media element's request failed.
    pub fn media_failed(&mut self, id: u64) {
        mse::media_event(&mut self.context, id, mse::MediaEvent::Failed);
    }

    /// True when a media element's file source has something to tell
    /// its element (`media_settle`).
    pub fn media_pending(&self) -> bool {
        mse::media_pending(&self.context)
    }

    /// Tell the media elements what they have to hear (a task; the
    /// document must be lent): the elements the tree noted (made with a
    /// `src`, a `src` set, a `<source>` inserted) run their algorithms
    /// as if a script had looked at them, and what the file sources
    /// learned from the network reaches their elements.
    pub fn media_settle(&mut self) {
        for err in mse::settle(&mut self.context) {
            self.report_uncaught(&err);
        }
        self.microtask_checkpoint();
    }

    /// True while a media element delays the document's load event.
    pub fn media_delays_load(&self) -> bool {
        mse::delaying(&self.context)
    }

    /// What changed in what media elements show (natural sizes, the
    /// pictures of playing videos, elements that stopped playing) since
    /// this was last asked.
    pub fn take_video_updates(&mut self) -> Vec<VideoUpdate> {
        mse::take_updates(&self.context)
    }

    /// What the controls of the media elements that have `controls`
    /// show now (the tab draws them). Reads no tree: the document need
    /// not be lent.
    pub fn media_controls(&mut self) -> Vec<(NodeId, MediaControls)> {
        mse::media_controls(&mut self.context)
    }

    /// The user did something with the controls of the media element
    /// `node` (a task; the document must be lent).
    pub fn media_act(&mut self, node: NodeId, action: MediaAction) {
        if let Some(err) = mse::media_act(&mut self.context, node, action) {
            self.report_uncaught(&err);
        }
        self.microtask_checkpoint();
    }

    /// One of the animations' frame steps (`update`, `send`, `end`).
    fn animations_step(&mut self, step: impl Fn(&animations::Animations) -> Option<boa_engine::JsObject>, args: &[JsValue]) {
        let Some(function) = self.context.get_data::<animations::SharedAnimations>().and_then(|a| step(a)) else { return };
        if let Err(err) = function.call(&JsValue::undefined(), args, &mut self.context) {
            self.report_uncaught(&err);
        }
        self.microtask_checkpoint();
    }

    /// Run the animation frame callbacks queued so far, each as a task,
    /// with the frame's timestamp in milliseconds. Callbacks requested
    /// while running wait for the next frame. Returns whether any ran.
    pub fn run_animation_frames(&mut self, time_ms: f64) -> bool {
        // "Update animations and send events" comes first in a frame:
        // the timelines take the frame's time, then a microtask
        // checkpoint, then the animations' events.
        self.animations_step(|a| a.update.borrow().clone(), &[JsValue::from(time_ms)]);
        self.animations_step(|a| a.send.borrow().clone(), &[]);
        let ran = self.run_frame_callbacks(time_ms);
        self.animations_step(|a| a.end.borrow().clone(), &[]);
        ran
    }

    fn run_frame_callbacks(&mut self, time_ms: f64) -> bool {
        let batch = std::mem::take(&mut self.frames.borrow_mut().pending);
        let ran = !batch.is_empty();
        for (_, callback) in batch {
            if let Err(err) = callback.call(&JsValue::undefined(), &[JsValue::from(time_ms)], &mut self.context) {
                self.report_uncaught(&err);
            }
            self.microtask_checkpoint();
        }
        ran
    }

    /// Console output since the last call, uncaught errors included.
    pub fn take_console(&mut self) -> Vec<ConsoleLine> {
        std::mem::take(&mut *self.console.borrow_mut())
    }

    /// An uncaught error: Uncaught and the error, its stack under it
    /// (as the engine writes it), the first frame as the source.
    fn report_uncaught(&mut self, err: &boa_engine::JsError) {
        if errors::fire_error_event(err, &mut self.context) {
            return;
        }
        let (text, source) = uncaught_text("Uncaught", err, &mut self.context);
        self.console.borrow_mut().push(ConsoleLine {
            level: ConsoleLevel::Error,
            text,
            source,
        });
    }

    fn collect_job_errors(&mut self) {
        let mut errors = std::mem::take(&mut *self.executor.errors.borrow_mut());
        // Listeners that threw during a dispatch.
        errors.append(&mut self.dom.borrow_mut().events.errors);
        let mut console = self.console.borrow_mut();
        console.extend(errors.into_iter().map(|text| ConsoleLine {
            level: ConsoleLevel::Error,
            source: first_frame(&text),
            text,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> ScriptHost {
        ScriptHost::new(Some(Url::parse("https://example.test/app/").expect("url")), "browser/test").expect("script host")
    }

    #[test]
    fn request_referrer_and_policy_follow_the_constructor() {
        let mut h = host();
        let e = |h: &mut ScriptHost, s: &str| h.eval_to_string(s).expect("eval");
        assert_eq!(e(&mut h, "var r0 = new Request('/a'); [r0.referrer, JSON.stringify(r0.referrerPolicy)].join()"), "\"about:client,\\\"\\\"\"");
        assert_eq!(e(&mut h, "JSON.stringify(new Request('/a', {referrer: ''}).referrer)"), "\"\\\"\\\"\"");
        assert_eq!(e(&mut h, "new Request('/a', {referrer: '/x?q#f'}).referrer"), "\"https://example.test/x?q#f\"");
        assert_eq!(e(&mut h, "new Request('/a', {referrer: 'https://other.test/'}).referrer"), "\"about:client\"", "cross-origin: the client's");
        assert_eq!(e(&mut h, "new Request('/a', {referrer: 'about:client'}).referrer"), "\"about:client\"");
        assert_eq!(e(&mut h, "try { new Request('/a', {referrer: 'http://[bad'}); 'no' } catch (x) { x.name }"), "\"TypeError\"");
        assert_eq!(e(&mut h, "try { new Request('/a', {referrerPolicy: 'bogus'}); 'no' } catch (x) { x.name }"), "\"TypeError\"");
        // From a Request: kept with an empty init, reset by a non-empty
        // one (the init's own members win).
        e(&mut h, "var r = new Request('/a', {referrer: '/x', referrerPolicy: 'origin'})");
        assert_eq!(e(&mut h, "var c = new Request(r); [c.referrer, c.referrerPolicy].join()"), "\"https://example.test/x,origin\"");
        assert_eq!(e(&mut h, "var c = new Request(r, {method: undefined}); [c.referrer, c.referrerPolicy].join()"), "\"https://example.test/x,origin\"");
        assert_eq!(e(&mut h, "var c = new Request(r, {method: 'POST'}); [c.referrer, JSON.stringify(c.referrerPolicy)].join()"), "\"about:client,\\\"\\\"\"");
        assert_eq!(e(&mut h, "var c = new Request(r, {referrerPolicy: 'same-origin'}); [c.referrer, c.referrerPolicy].join()"), "\"about:client,same-origin\"");
        // The init's members are read once each, in lexicographic order.
        assert_eq!(
            e(&mut h, "var seen = []; new Request('/a', new Proxy({}, { get(t, k) { seen.push(String(k)); } })); seen.join()"),
            "\"body,cache,credentials,duplex,headers,integrity,keepalive,method,mode,priority,redirect,referrer,referrerPolicy,signal,window\""
        );
    }

    #[test]
    fn inline_scripts_keep_their_policy_for_dynamic_imports() {
        use browser_ipc_types::ReferrerPolicy as P;
        let mut h = host();
        let base = url("https://example.test/app/page");
        h.run_inline_script("import('./x.js').catch(() => {});", &base, P::Origin);
        h.run_inline_script("import('./y.js').catch(() => {});", &base, P::NoReferrer);
        // Two external scripts of one URL, each with its element's policy.
        let ext = url("https://cdn.test/lib.js");
        h.run_script_from("import('./e1.js').catch(() => {});", Some(&ext), P::SameOrigin);
        h.run_script_from("import('./e2.js').catch(() => {});", Some(&ext), P::UnsafeUrl);
        let got = h.take_module_requests();
        let find = |u: &str| got.iter().find(|m| m.url.as_str() == u).cloned().expect(u);
        // Each with its own element's policy, and its base URL as the
        // referrer (an inline script's is the document's base URL).
        let x = find("https://example.test/app/x.js");
        assert_eq!((x.policy, x.referrer), (P::Origin, Some(base.clone())));
        assert_eq!(find("https://example.test/app/y.js").policy, P::NoReferrer);
        let e1 = find("https://cdn.test/e1.js");
        assert_eq!((e1.policy, e1.referrer), (P::SameOrigin, Some(ext.clone())));
        assert_eq!(find("https://cdn.test/e2.js").policy, P::UnsafeUrl);
        // An inline script's error names no path of its own.
        h.run_inline_script("null.y;", &base, P::Empty);
        let out: Vec<String> = h.take_console().into_iter().map(|l| l.text).collect();
        assert!(out.iter().any(|l| l.contains("TypeError")) && !out.iter().any(|l| l.contains('#')), "{out:?}");
    }

    #[test]
    fn window_location_navigator_and_document_report_and_request() {
        let mut h = host();
        h.set_document_info(
            Some(url("https://user@example.test:8443/a/b.html?q=1#frag")),
            "Hello".to_owned(),
            "interactive",
            "windows-1252",
            true,
        );
        assert_eq!(h.eval_to_string("window === globalThis && self === window && top === window && frames === window && parent === window").as_deref(), Ok("true"));
        assert_eq!(
            h.eval_to_string("[location.href, location.protocol, location.host, location.hostname, location.port, location.pathname, location.search, location.hash, location.origin, String(location)].join('|')").as_deref(),
            Ok("\"https://user@example.test:8443/a/b.html?q=1#frag|https:|example.test:8443|example.test|8443|/a/b.html|?q=1|#frag|https://example.test:8443|https://user@example.test:8443/a/b.html?q=1#frag\"")
        );
        assert_eq!(
            h.eval_to_string("[document.URL === location.href, document.location === location, document.defaultView === window, document.readyState, document.title, document.characterSet, navigator.userAgent, navigator.language, navigator.languages.length, navigator.onLine, navigator.cookieEnabled, typeof navigator.platform].join('|')").as_deref(),
            Ok("\"true|true|true|interactive|Hello|windows-1252|browser/test|en-US|2|true|true|string\"")
        );
        // Encoding and mode come from the parser; the domain is the
        // origin's host and cannot be changed; no frames, no ancestors.
        assert_eq!(
            h.eval_to_string("document.domain = 'example.test'; [document.charset, document.inputEncoding, document.compatMode, document.domain, document.referrer, document.contentType, location.ancestorOrigins.length, String(location.ancestorOrigins.item(0)), location.ancestorOrigins.contains('x')].join('|')").as_deref(),
            Ok("\"windows-1252|windows-1252|BackCompat|example.test||text/html|0|null|false\"")
        );
        h.set_document_info(Some(url("https://user@example.test:8443/a/b.html?q=1#frag")), "Hello".to_owned(), "interactive", "UTF-8", false);
        assert_eq!(h.eval_to_string("document.compatMode + '|' + document.characterSet").as_deref(), Ok("\"CSS1Compat|UTF-8\""));
        h.run_script(
            "document.title = 'New'; console.log(document.title); \
             location.assign('../c.html'); location.replace('https://other.test/'); location.hash = 'x'; location.href = '/root'; location.reload(); \
             try { location.assign('http://[bad'); } catch (e) { console.log(e.name); }",
        );
        assert_eq!(lines(&mut h), vec!["New".to_owned(), "SyntaxError".to_owned()]);
        let u = |s: &str| url(s);
        assert_eq!(
            h.take_requests(),
            vec![
                HostRequest::SetTitle("New".to_owned()),
                HostRequest::Navigate { url: u("https://user@example.test:8443/c.html"), replace: false },
                HostRequest::Navigate { url: u("https://other.test/"), replace: true },
                // `hash`: a fragment of the document, navigated to at once.
                HostRequest::FragmentNavigate { url: u("https://user@example.test:8443/a/b.html?q=1#x"), replace: false },
                HostRequest::Navigate { url: u("https://user@example.test:8443/root"), replace: false },
                HostRequest::Reload,
            ]
        );
        assert!(h.take_requests().is_empty());
        // Without a document URL, `location` is about:blank.
        let mut blank = ScriptHost::new(None, "ua").expect("host");
        assert_eq!(
            blank.eval_to_string("[location.href, location.origin, document.domain, document.characterSet, document.compatMode].join('|')").as_deref(),
            Ok("\"about:blank|null||UTF-8|CSS1Compat\"")
        );
    }

    fn url(s: &str) -> Url {
        Url::parse(s).expect("url")
    }

    /// Named access on the window (HTML §7.2.2.3): ids of HTML elements,
    /// `name` of `embed`/`form`/`img`/`object`, a collection for several,
    /// live, shadowed by real globals and variables, not definable.
    #[test]
    fn window_named_access() {
        let mut h = host();
        let doc = browser_dom::parse_html(
            b"<!DOCTYPE html><body><div id=foo></div><img name=pic><p id=dup></p><p id=dup></p>\
              <span id=taken></span><b id=document></b><form name=f></form><a name=anchor></a>\
              <svg><circle id=circ /></svg></body>",
        );
        h.lend_document(doc, false, Default::default());
        let s = |h: &mut ScriptHost, src: &str| h.eval_to_string(src).map_err(|e| e.to_string());
        assert_eq!(
            s(&mut h, "[foo === document.getElementById('foo'), window.pic === document.querySelector('img'), f.tagName, \
                       dup instanceof HTMLCollection, dup.length, dup[1] === document.querySelectorAll('p')[1], \
                       'foo' in window, window.nope === undefined, typeof anchor, typeof circ, document instanceof Document].join('|')").as_deref(),
            Ok("\"true|true|FORM|true|2|true|true|true|undefined|undefined|true\"")
        );
        // Variables and assignments shadow; a missing name is a ReferenceError.
        assert_eq!(
            s(&mut h, "var taken = 1; foo = 2; [taken, foo, window.hasOwnProperty('foo')].join('|')").as_deref(),
            Ok("\"1|2|true\"")
        );
        assert!(s(&mut h, "nope").is_err());
        // Live with the tree; the prototype object refuses definitions.
        assert_eq!(
            s(&mut h, "var e = document.createElement('i'); e.id = 'late'; document.body.append(e); var a = typeof late; e.remove(); \
                       var named = Object.getPrototypeOf(Window.prototype), names = Object.getOwnPropertyNames(named); \
                       var refused = false; try { Object.defineProperty(named, 'x', { value: 1 }); } catch (err) { refused = err instanceof TypeError; } \
                       [a, typeof late, names.includes('pic'), names.includes('dup'), refused, Object.getPrototypeOf(window) === Window.prototype, \
                        Object.getPrototypeOf(named) === EventTarget.prototype, window instanceof Window, window instanceof EventTarget].join('|')").as_deref(),
            Ok("\"object|undefined|true|true|true|true|true|true|true\"")
        );
    }

    #[test]
    fn dom_wrappers_traverse_and_read_the_lent_document() {
        let mut h = host();
        let doc = browser_dom::parse_html(
            b"<!DOCTYPE html><html><head><title>T</title></head>\
              <body id=b class='x y'><p id=p class=' a  b a '>Hello <b>world</b><!-- c --></p>\
              <svg><circle r=1></circle></svg></body></html>",
        );
        h.lend_document(doc, false, Default::default());
        let s = |h: &mut ScriptHost, src: &str| h.eval_to_string(src).map_err(|e| e.to_string());

        // The document node and the classes.
        assert_eq!(
            s(&mut h, "[document.nodeType, document.nodeName, document.documentElement.tagName, document.body.id, document.head.firstChild.nodeName, document.head.firstChild.textContent, document.firstChild.nodeType, document.firstChild.nodeName, String(document.firstChild.textContent)].join('|')").as_deref(),
            Ok("\"9|#document|HTML|b|TITLE|T|10|html|null\"")
        );
        assert_eq!(
            s(&mut h, "var p = document.body.firstElementChild, b = p.firstElementChild, svg = p.nextElementSibling; \
                       [document instanceof Document, document instanceof Node, !(document instanceof Element), document.body instanceof HTMLElement, document.body instanceof Element, \
                        p.firstChild instanceof Text, p.firstChild instanceof CharacterData, p.firstChild instanceof Node, p.lastChild instanceof Comment, \
                        svg instanceof Element, !(svg instanceof HTMLElement), p.classList instanceof DOMTokenList, Object.getPrototypeOf(document) === HTMLDocument.prototype, document instanceof HTMLDocument].every(Boolean)").as_deref(),
            Ok("true")
        );
        // One wrapper per node.
        assert_eq!(
            s(&mut h, "[document.body === document.body, p === document.body.firstChild, document.body.parentNode === document.documentElement, document.documentElement.parentNode === document, document.ownerDocument === null, p.ownerDocument === document, p.isSameNode(document.body.firstChild), !p.isSameNode(b)].every(Boolean)").as_deref(),
            Ok("true")
        );
        // Traversal.
        assert_eq!(
            s(&mut h, "[p.childNodes.length, p.children.length, p.childElementCount, JSON.stringify(p.firstChild.nodeValue), p.firstChild.data, p.firstChild.length, p.textContent, JSON.stringify(p.lastChild.data), String(p.lastChild.nodeValue), b.previousSibling.nodeType, b.nextSibling.nodeType, p.lastElementChild.tagName, p.firstElementChild === b, String(p.previousSibling), String(p.previousElementSibling), String(svg.nextElementSibling), p.parentElement.id, p.hasChildNodes(), b.firstChild.hasChildNodes(), p.isConnected, document.isConnected].join('|')").as_deref(),
            Ok("\"3|1|1|\\\"Hello \\\"|Hello |6|Hello world|\\\" c \\\"| c |3|8|B|true|null|null|null|b|true|false|true|true\"")
        );
        assert_eq!(
            s(&mut h, "[document.contains(p), p.contains(p), p.contains(b.firstChild), !p.contains(document.body), !p.contains(null), document.contains(document)].every(Boolean)").as_deref(),
            Ok("true")
        );
        // Attributes and classes.
        assert_eq!(
            s(&mut h, "[p.getAttribute('ID'), String(p.getAttribute('nope')), p.hasAttribute('class'), p.hasAttribute('CLASS'), p.hasAttributes(), b.hasAttributes(), p.getAttributeNames().join(','), JSON.stringify(p.className), p.id, b.id, p.classList.length, p.classList.contains('b'), p.classList.contains('c'), p.classList.item(0), p.classList.item(1), String(p.classList.item(2)), String(p.classList.item(-1)), JSON.stringify(String(p.classList)), JSON.stringify(p.classList.value)].join('|')").as_deref(),
            Ok("\"p|null|true|true|true|false|id,class|\\\" a  b a \\\"|p||2|true|false|a|b|null|null|\\\" a  b a \\\"|\\\" a  b a \\\"\"")
        );
        // Namespaces and names.
        assert_eq!(
            s(&mut h, "[svg.tagName, svg.localName, svg.namespaceURI, svg.firstElementChild.tagName, svg.firstElementChild.getAttribute('r'), p.localName, p.namespaceURI, p.nodeName].join('|')").as_deref(),
            Ok("\"svg|svg|http://www.w3.org/2000/svg|circle|1|p|http://www.w3.org/1999/xhtml|P\"")
        );
        // Constants, constructors and wrong receivers.
        assert_eq!(
            s(&mut h, "[Node.ELEMENT_NODE, p.ELEMENT_NODE, Node.TEXT_NODE, Node.DOCUMENT_NODE, Element.prototype instanceof Node, Object.getPrototypeOf(HTMLElement) === Element].join('|')").as_deref(),
            Ok("\"1|1|3|9|true|true\"")
        );
        assert_eq!(
            s(&mut h, "var errs = []; try { new Node() } catch (e) { errs.push(e.name) } try { new Element() } catch (e) { errs.push(e.name) } \
                       try { Object.getOwnPropertyDescriptor(Node.prototype, 'nodeType').get.call({}) } catch (e) { errs.push(e.name) } \
                       try { Node.prototype.contains.call(1, p) } catch (e) { errs.push(e.name) } errs.join(',')").as_deref(),
            Ok("\"TypeError,TypeError,TypeError,TypeError\"")
        );
        // Item 3.1's document properties still live, now on the prototype.
        assert_eq!(
            s(&mut h, "[document.readyState, document.location === location, document.defaultView === window, document.characterSet, document.compatMode, document.contentType, document.referrer === ''].join('|')").as_deref(),
            Ok("\"loading|true|true|UTF-8|CSS1Compat|text/html|true\"")
        );

        // The tab takes the document back and changes it; a wrapper whose
        // node is gone reads as detached and empty, the rest go on.
        let mut doc = h.reclaim_document();
        assert_eq!(doc.title().as_deref(), Some("T"));
        let p_id = doc.children(doc.body().expect("body")).next().expect("p");
        doc.remove_subtree(p_id);
        assert_eq!(h.eval_to_string("String(document.body)").as_deref(), Ok("\"null\""), "nothing is lent between calls");
        h.lend_document(doc, false, Default::default());
        assert_eq!(
            s(&mut h, "[String(p.parentNode), JSON.stringify(p.textContent), p.childNodes.length, p.nodeType, p.isConnected, String(p.getAttribute('id')), p.classList.length, document.body.firstElementChild === svg, !document.contains(p), svg.isConnected].join('|')").as_deref(),
            Ok("\"null|\\\"\\\"|0|0|false|null|0|true|true|true\"")
        );
        let doc = h.reclaim_document();
        assert_eq!(doc.children(doc.body().expect("body")).count(), 1);
    }

    fn lines(h: &mut ScriptHost) -> Vec<String> {
        h.take_console().into_iter().map(|l| l.text).collect()
    }

    #[test]
    fn dom_mutation_moves_nodes_edits_attributes_and_reports_changes() {
        let mut h = host();
        let doc = browser_dom::parse_html(
            b"<!DOCTYPE html><html><head></head><body><div id=a><p id=p>one</p><span id=s>two</span></div><div id=b></div></body></html>",
        );
        let before = doc.node_count();
        h.lend_document(doc, false, Default::default());
        let s = |h: &mut ScriptHost, src: &str| h.eval_to_string(src).map_err(|e| e.to_string());

        // Creating detached nodes is not a change the tab needs to see.
        assert_eq!(
            s(&mut h, "var a = document.getElementById; var A = document.body.firstElementChild, B = A.nextElementSibling, p = A.firstElementChild, sp = p.nextElementSibling; \
                       var n = document.createElement('P'), t = document.createTextNode('new'), c = document.createComment('x'); \
                       [n.tagName, n instanceof HTMLElement, String(n.parentNode), n.isConnected, t.data, t instanceof Text, c.nodeType].join('|')").as_deref(),
            Ok("\"P|true|null|false|new|true|8\"")
        );
        assert!(!h.take_dom_mutated());
        // appendChild attaches and returns the child; a connected node is moved.
        assert_eq!(
            s(&mut h, "[n.appendChild(t) === t, n.textContent, B.appendChild(n) === n, n.parentNode === B, n.isConnected, B.appendChild(p) === p, A.children.length, B.children.length, B.lastChild === p].join('|')").as_deref(),
            Ok("\"true|new|true|true|true|true|1|2|true\"")
        );
        assert!(h.take_dom_mutated());
        assert!(!h.take_dom_mutated(), "reported once");
        // insertBefore with and without a reference, before itself, and replaceChild.
        assert_eq!(
            s(&mut h, "[A.insertBefore(p, sp) === p, A.firstChild === p, A.insertBefore(p, p) === p, A.firstChild === p, A.insertBefore(n, null) === n, A.lastChild === n, \
                       B.children.length, A.replaceChild(c, sp) === sp, String(sp.parentNode), A.childNodes[1] === c, A.replaceChild(c, c) === c, A.childNodes.length].join('|')").as_deref(),
            Ok("\"true|true|true|true|true|true|0|true|null|true|true|3\"")
        );
        // removeChild returns the node, which lives on detached; remove() too.
        assert_eq!(
            s(&mut h, "var r = A.removeChild(n); n.remove(); [r === n, String(n.parentNode), n.textContent, A.childNodes.length, (c.remove(), A.childNodes.length), c.isConnected].join('|')").as_deref(),
            Ok("\"true|null|new|2|1|false\"")
        );
        assert!(h.take_dom_mutated());
        // Errors by DOMException name, or TypeError for a non-node.
        assert_eq!(
            s(&mut h, "var errs = []; var tryit = f => { try { f() } catch (e) { errs.push(e.name) } }; \
                       tryit(() => A.appendChild(document.body)); tryit(() => p.appendChild(p)); tryit(() => A.appendChild(document)); \
                       tryit(() => A.insertBefore(n, sp)); tryit(() => A.removeChild(sp)); tryit(() => A.replaceChild(n, sp)); \
                       tryit(() => A.appendChild({})); tryit(() => A.appendChild(null)); tryit(() => p.firstChild.appendChild(n)); \
                       tryit(() => document.appendChild(t)); tryit(() => document.appendChild(n)); tryit(() => document.createElement('1x')); \
                       tryit(() => A.setAttribute('a b', '1')); tryit(() => A.classList.add('')); tryit(() => A.classList.add('a b')); errs.join(',')").as_deref(),
            Ok("\"HierarchyRequestError,HierarchyRequestError,HierarchyRequestError,NotFoundError,NotFoundError,NotFoundError,TypeError,TypeError,HierarchyRequestError,HierarchyRequestError,HierarchyRequestError,InvalidCharacterError,InvalidCharacterError,SyntaxError,InvalidCharacterError\"")
        );
        assert!(!h.take_dom_mutated(), "refused changes change nothing");
        // Attributes, id, className, classList.
        assert_eq!(
            s(&mut h, "A.setAttribute('DATA-X', '1'); A.id = 'A'; A.className = 'q'; \
                       [A.getAttribute('data-x'), A.id, A.getAttribute('class'), A.toggleAttribute('hidden'), A.hasAttribute('hidden'), A.toggleAttribute('hidden', true), A.toggleAttribute('hidden'), A.hasAttribute('hidden'), A.toggleAttribute('hidden', false), \
                        (A.removeAttribute('data-x'), A.hasAttribute('data-x')), A.getAttributeNames().join(',')].join('|')").as_deref(),
            Ok("\"1|A|q|true|true|true|false|false|false|false|id,class\"")
        );
        assert_eq!(
            s(&mut h, "A.classList.add('x', 'y', 'x'); A.classList.remove('q'); \
                       [A.className, A.classList.toggle('x'), A.classList.toggle('x'), A.classList.toggle('y', true), A.classList.toggle('z', false), A.classList.replace('y', 'w'), A.classList.replace('nope', 'v'), A.classList.replace('x', 'w'), A.className, A.classList.length, \
                        (A.classList.remove('w'), JSON.stringify(A.className)), (B.classList.remove('nothing'), B.hasAttribute('class'))].join('|')").as_deref(),
            Ok("\"x y|false|true|true|false|true|false|true|w|1|\\\"\\\"|false\"")
        );
        assert!(h.take_dom_mutated());
        // textContent, data and nodeValue setters.
        assert_eq!(
            s(&mut h, "p.textContent = 'uno'; var tx = p.firstChild; tx.data = 'un'; tx.nodeValue = tx.nodeValue + 'o!'; p.appendChild(document.createTextNode('?')); \
                       var kept = p.lastChild; p.textContent = null; sp.textContent = 'x'; \
                       [tx.data, tx.length, String(tx.parentNode), kept.data, p.childNodes.length, JSON.stringify(p.textContent), sp.textContent, (document.textContent = 'z', String(document.textContent))].join('|')").as_deref(),
            Ok("\"uno!|4|null|?|0|\\\"\\\"|x|null\"")
        );
        // Freed or kept: `p.textContent = null` freed nothing a wrapper
        // holds (both text nodes have one); `A.textContent = ''` frees the
        // unwrapped nodes under it only.
        let doc = h.reclaim_document();
        let after = doc.node_count();
        h.lend_document(doc, false, Default::default());
        assert_eq!(s(&mut h, "A.textContent = ''; [A.childNodes.length, String(p.parentNode), p.isConnected, tx.data].join('|')").as_deref(), Ok("\"0|null|false|uno!\""));
        let doc = h.reclaim_document();
        assert_eq!(doc.node_count(), after, "wrapped subtrees are detached, not freed");
        assert!(doc.node_count() >= before - 1);

        // While the parser is running nothing is freed, even unwrapped.
        let mut doc = browser_dom::parse_html(b"<body><div id=x><i>a</i><i>b</i></div></body>");
        let count = doc.node_count();
        h.lend_document(std::mem::take(&mut doc), true, Default::default());
        assert_eq!(s(&mut h, "var X = document.body.firstElementChild; X.textContent = ''; X.childNodes.length").as_deref(), Ok("0"));
        let doc = h.reclaim_document();
        assert_eq!(doc.node_count(), count, "nodes stay for the parser");
        h.lend_document(doc, false, Default::default());
        assert_eq!(s(&mut h, "X.textContent = 'fresh'; X.textContent = ''; X.childNodes.length").as_deref(), Ok("0"));
        let doc = h.reclaim_document();
        assert_eq!(doc.node_count(), count, "an unwrapped text node is freed once the parser is done");
    }

    #[test]
    fn dom_lookups_inner_html_and_dataset() {
        let mut h = host();
        let doc = browser_dom::parse_html(
            b"<!DOCTYPE html><html><head><title>Q</title></head>\
              <body><div id=main class='a b'><p class='x y' lang=en data-foo-bar='1' data-x='2'>one</p><p>two</p><a href=#>l</a>\
              <ul><li>1</li><li class=x>2</li></ul></div><div id=other><svg><circle></circle></svg></div></body></html>",
        );
        let mut states = browser_style::ElementStates::default();
        let link = doc
            .descendants(doc.root())
            .find(|&n| doc.element(n).is_some_and(|e| &*e.name.local == "a"))
            .expect("a");
        states.set_chain(&doc, Some(link), browser_style::ElementStates::HOVER);
        h.lend_document(doc, false, states);
        let s = |h: &mut ScriptHost, src: &str| h.eval_to_string(src).map_err(|e| e.to_string());

        // Selectors go through the style crate's matcher, states included.
        assert_eq!(
            s(&mut h, "var main = document.getElementById('main'); \
                       [main.id, String(document.getElementById('nope')), document.querySelector('p.x').textContent, document.querySelectorAll('p').length, main.querySelectorAll('li').length, \
                        document.querySelector('#main > p + p').textContent, document.querySelectorAll('.x').length, main.querySelectorAll('.x, li').length, \
                        String(document.querySelector('.nope')), document.querySelectorAll('.nope').length, document.querySelector('a:hover') !== null, String(document.querySelector('p:hover')), \
                        document.querySelector('[lang=en]').className, document.querySelector('li:nth-child(2)').textContent, main.querySelector('div') === null].join('|')").as_deref(),
            Ok("\"main|null|one|2|2|two|2|3|null|0|true|null|x y|2|true\"")
        );
        assert_eq!(
            s(&mut h, "var p = document.querySelector('p'); \
                       [p.matches('p.x'), p.matches('.nope'), p.matches('#main p:first-child'), p.closest('div').id, p.closest('p') === p, String(p.closest('.nope')), p.closest('body').tagName, \
                        p.firstChild.nodeType, document.querySelector('circle').namespaceURI].join('|')").as_deref(),
            Ok("\"true|false|true|main|true|null|BODY|3|http://www.w3.org/2000/svg\"")
        );
        assert_eq!(
            s(&mut h, "var errs = []; try { document.querySelector('p[') } catch (e) { errs.push(e.name) } try { p.matches('') } catch (e) { errs.push(e.name) } try { document.querySelectorAll(':nope') } catch (e) { errs.push(e.name) } errs.join(',')").as_deref(),
            Ok("\"SyntaxError,SyntaxError,SyntaxError\"")
        );
        // getElementsBy*.
        assert_eq!(
            s(&mut h, "[document.getElementsByClassName('x').length, document.getElementsByClassName('x y').length, document.getElementsByClassName('y x')[0] === p, document.getElementsByClassName('').length, main.getElementsByClassName('a').length, \
                        document.getElementsByTagName('p').length, document.getElementsByTagName('P').length, document.getElementsByTagName('*').length, main.getElementsByTagName('li').length, document.getElementsByTagName('circle').length, document.getElementsByTagName('nope').length].join('|')").as_deref(),
            Ok("\"2|1|true|0|0|2|2|14|2|1|0\"")
        );
        // innerHTML and outerHTML.
        assert_eq!(
            s(&mut h, "[p.innerHTML, p.outerHTML, main.querySelector('ul').innerHTML, document.querySelector('svg').outerHTML, document.createElement('br').outerHTML].join('|')").as_deref(),
            Ok("\"one|<p class=\\\"x y\\\" lang=\\\"en\\\" data-foo-bar=\\\"1\\\" data-x=\\\"2\\\">one</p>|<li>1</li><li class=\\\"x\\\">2</li>|<svg><circle></circle></svg>|<br>\"")
        );
        assert!(!h.take_dom_mutated());
        assert_eq!(
            s(&mut h, "var li = main.querySelector('li'); var ul = li.parentNode; ul.innerHTML = '<li id=n>new</li> text &amp; <b>bold</b>'; \
                       [ul.childNodes.length, ul.children.length, ul.firstChild.id, ul.firstChild.textContent, ul.childNodes[1].data, ul.innerHTML, String(li.parentNode), ul.querySelector('b').innerHTML, \
                        (ul.innerHTML = '', ul.childNodes.length), (ul.innerHTML = 'plain', ul.firstChild.nodeType), (document.body.innerHTML.indexOf('<div id=\"main\"') === 0)].join('|')").as_deref(),
            Ok("\"3|2|n|new| text & |<li id=\\\"n\\\">new</li> text &amp; <b>bold</b>|null|bold|0|3|true\"")
        );
        assert!(h.take_dom_mutated());
        // The fragment parser takes the context into account.
        assert_eq!(
            s(&mut h, "var t = document.createElement('table'); t.innerHTML = '<tr><td>c</td></tr>'; var sc = document.createElement('script'); sc.innerHTML = 'if (a < b) {}'; var tm = document.createElement('template'); tm.innerHTML = '<p>in</p>'; \
                       [t.innerHTML, t.firstChild.tagName, sc.firstChild.data, sc.innerHTML, tm.childNodes.length, tm.innerHTML].join('|')").as_deref(),
            Ok("\"<tbody><tr><td>c</td></tr></tbody>|TBODY|if (a < b) {}|if (a < b) {}|0|<p>in</p>\"")
        );
        assert!(!h.take_dom_mutated(), "detached elements change nothing visible");
        // dataset: live, camelCase both ways, write through, delete, keys.
        assert_eq!(
            s(&mut h, "var ds = p.dataset; ds.newOne = 5; delete ds.x; \
                       [ds.fooBar, 'fooBar' in ds, 'x' in ds, String(ds.x), p.getAttribute('data-new-one'), Object.keys(ds).join(','), JSON.stringify(ds), p.dataset.fooBar === ds.fooBar, (p.setAttribute('data-late', 'L'), ds.late), typeof ds.toString].join('|')").as_deref(),
            Ok("\"1|true|false|undefined|5|fooBar,newOne|{\\\"fooBar\\\":\\\"1\\\",\\\"newOne\\\":\\\"5\\\"}|true|L|function\"")
        );
        assert!(h.take_dom_mutated());
        assert_eq!(
            s(&mut h, "var e = []; try { ds['-bad'] = 1 } catch (x) { e.push(x.name) } try { ds['a b'] = 1 } catch (x) { e.push(x.name) } ds['a-B'] = 1; [e.join(','), p.getAttribute('data-a--b')].join('|')").as_deref(),
            Ok("\"SyntaxError,InvalidCharacterError|1\"")
        );
    }

    #[test]
    fn dom_fragments_live_collections_clone_adjacent_and_namespaces() {
        let mut h = host();
        let doc = browser_dom::parse_html(
            b"<!DOCTYPE html><html><head></head><body><ul id=ul><li id=a>1</li><li id=b name=bee>2</li></ul>\
              <div id=d>t<b>x</b></div><template id=tp><i>in</i></template></body></html>",
        );
        h.lend_document(doc, false, Default::default());
        let s = |h: &mut ScriptHost, src: &str| h.eval_to_string(src).map_err(|e| e.to_string());

        // Live collections follow the tree; querySelectorAll is a snapshot.
        assert_eq!(
            s(&mut h, "var ul = document.getElementById('ul'); var kids = ul.childNodes, ch = ul.children, lis = document.getElementsByTagName('li'), all = document.querySelectorAll('li'); \
                       var before = [kids.length, ch.length, lis.length, all.length].join(','); \
                       var li = document.createElement('li'); li.id = 'c'; ul.appendChild(li); \
                       [before, kids.length, ch.length, lis.length, all.length, kids[2] === li, ch[2] === li, lis.item(2) === li, lis.namedItem('bee').id, String(lis.namedItem('zz')), \
                        kids instanceof NodeList, ch instanceof HTMLCollection, lis instanceof HTMLCollection, all instanceof NodeList, Array.from(ch).length, [...kids].length, Object.keys(kids).join(','), \
                        2 in kids, 3 in kids, String(kids[5]), String(kids.item(-1)), typeof kids.forEach, typeof ch.forEach, kids.length in kids].join('|')").as_deref(),
            Ok("\"2,2,2,2|3|3|3|2|true|true|true|b|null|true|true|true|true|3|3|0,1,2|true|false|undefined|null|function|undefined|false\"")
        );
        assert_eq!(
            s(&mut h, "var seen = []; kids.forEach((n, i) => seen.push(i + n.id)); for (const n of ch) seen.push(n.tagName); seen.join()").as_deref(),
            Ok("\"0a,1b,2c,LI,LI,LI\"")
        );
        assert!(h.take_dom_mutated());
        // One classList and one dataset per element.
        assert_eq!(s(&mut h, "ul.classList === ul.classList && li.dataset === li.dataset && ul.classList !== li.classList").as_deref(), Ok("true"));
        // Fragments: built detached, emptied into the parent on insertion.
        assert_eq!(
            s(&mut h, "var f = document.createDocumentFragment(); f.append(document.createElement('li'), 'txt'); \
                       var r = [f.nodeType, f.nodeName, f.childNodes.length, f.textContent, f instanceof DocumentFragment, f instanceof Node, f.querySelector('li') !== null, f.children.length, String(f.parentNode), f.isConnected]; \
                       var ret = ul.appendChild(f); r.push(ret === f, f.childNodes.length, ul.childNodes.length, ul.lastChild.data, kids.length); r.join('|')").as_deref(),
            Ok("\"11|#document-fragment|2|txt|true|true|true|1|null|false|true|0|5|txt|5\"")
        );
        assert!(h.take_dom_mutated());
        assert_eq!(
            s(&mut h, "var tp = document.getElementById('tp'); [tp.content instanceof DocumentFragment, tp.content.childNodes.length, tp.content.firstChild.tagName, tp.childNodes.length, String(ul.content)].join('|')").as_deref(),
            Ok("\"true|1|I|0|null\"")
        );
        // cloneNode and normalize.
        assert_eq!(
            s(&mut h, "var d = document.getElementById('d'); var c1 = d.cloneNode(), c2 = d.cloneNode(true), tc = tp.cloneNode(true); \
                       [c1.childNodes.length, c2.childNodes.length, c2.id, c1 !== d, c2.isConnected, c2.innerHTML, c2.firstChild !== d.firstChild, tc.content.childNodes.length, tc.content !== tp.content].join('|')").as_deref(),
            Ok("\"0|2|d|true|false|t<b>x</b>|true|1|true\"")
        );
        assert!(!h.take_dom_mutated(), "clones are detached");
        assert_eq!(
            s(&mut h, "d.append('', 'y', 'z'); var n1 = d.childNodes.length; d.normalize(); [n1, d.childNodes.length, d.lastChild.data].join('|')").as_deref(),
            Ok("\"5|3|yz\"")
        );
        // ParentNode and ChildNode insertion with strings.
        assert_eq!(
            s(&mut h, "var box = document.createElement('div'); box.append('a', document.createElement('i')); box.prepend('z'); var i = box.querySelector('i'); i.before('p'); i.after('q', document.createElement('u')); \
                       var s1 = box.innerHTML; i.replaceWith('R'); var s2 = box.innerHTML; box.replaceChildren('only', i); var s3 = box.innerHTML; \
                       var errs = []; try { box.append(box) } catch (e) { errs.push(e.name) } try { i.after(box) } catch (e) { errs.push(e.name) } \
                       [s1, s2, s3, errs.join(','), box.childNodes.length, String(i.parentNode === box)].join('|')").as_deref(),
            Ok("\"zap<i></i>q<u></u>|zapRq<u></u>|only<i></i>|HierarchyRequestError,HierarchyRequestError|2|true\"")
        );
        // insertAdjacent*.
        assert_eq!(
            s(&mut h, "var host = document.createElement('div'); host.innerHTML = '<span id=s>mid</span>'; var sp = host.firstChild; \
                       sp.insertAdjacentHTML('beforebegin', '<b>1</b>'); sp.insertAdjacentHTML('afterbegin', '2'); sp.insertAdjacentText('beforeend', '3'); var e4 = sp.insertAdjacentElement('afterend', document.createElement('em')); \
                       var errs2 = []; try { sp.insertAdjacentHTML('nowhere', 'x') } catch (e) { errs2.push(e.name) } try { host.insertAdjacentHTML('beforebegin', 'x') } catch (e) { errs2.push(e.name) } \
                       [host.innerHTML, e4.tagName, String(host.insertAdjacentElement('afterend', e4)), errs2.join(',')].join('|')").as_deref(),
            Ok("\"<b>1</b><span id=\\\"s\\\">2mid3</span><em></em>|EM|null|SyntaxError,NoModificationAllowedError\"")
        );
        // Namespaces.
        assert_eq!(
            s(&mut h, "var svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg'); var c = document.createElementNS('http://www.w3.org/2000/svg', 'circle'); svg.appendChild(c); var xl = document.createElementNS('http://www.w3.org/2000/svg', 'svg:rect'); \
                       c.setAttributeNS('http://www.w3.org/1999/xlink', 'xlink:href', '#a'); c.setAttribute('r', '5'); \
                       var errs3 = []; try { document.createElementNS(null, 'a:b') } catch (e) { errs3.push(e.name) } try { c.setAttributeNS('', 'x:y', '1') } catch (e) { errs3.push(e.name) } \
                       [svg instanceof Element, !(svg instanceof HTMLElement), svg.namespaceURI, String(svg.prefix), xl.prefix, xl.localName, xl.tagName, c.getAttributeNS('http://www.w3.org/1999/xlink', 'href'), String(c.getAttributeNS(null, 'href')), \
                        c.hasAttributeNS('http://www.w3.org/1999/xlink', 'href'), c.getAttributeNS(null, 'r'), svg.getElementsByTagNameNS('http://www.w3.org/2000/svg', 'circle').length, svg.getElementsByTagNameNS('*', '*').length, \
                        document.getElementsByTagNameNS('http://www.w3.org/1999/xhtml', 'li').length, (c.removeAttributeNS('http://www.w3.org/1999/xlink', 'href'), c.hasAttribute('href')), errs3.join(','), \
                        document.createElementNS('http://www.w3.org/1999/xhtml', 'template').content instanceof DocumentFragment].join('|')").as_deref(),
            Ok("\"true|true|http://www.w3.org/2000/svg|null|svg|rect|svg:rect|#a|null|true|5|1|1|4|false|NamespaceError,NamespaceError|true\"")
        );
        // Element and CharacterData members refuse other receivers.
        assert_eq!(
            s(&mut h, "var t = document.createTextNode('t'); var e = []; \
                       try { Object.getOwnPropertyDescriptor(Element.prototype, 'tagName').get.call(t) } catch (x) { e.push(x.name) } \
                       try { Element.prototype.getAttribute.call(document, 'x') } catch (x) { e.push(x.name) } \
                       try { Object.getOwnPropertyDescriptor(CharacterData.prototype, 'data').get.call(document.body) } catch (x) { e.push(x.name) } \
                       try { Element.prototype.setAttribute.call(t, 'a', 'b') } catch (x) { e.push(x.name) } \
                       try { Element.prototype.querySelector.call(t, 'x') } catch (x) { e.push(x.name) } \
                       try { Element.prototype.matches.call(document, 'x') } catch (x) { e.push(x.name) } \
                       try { Object.getOwnPropertyDescriptor(Element.prototype, 'children').get.call(document); e.push('ok') } catch (x) { e.push(x.name) } \
                       try { Element.prototype.remove.call(document) } catch (x) { e.push(x.name) } e.join(',')").as_deref(),
            Ok("\"TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,ok,TypeError\"")
        );
    }

    #[test]
    fn events_dispatch_through_capture_target_and_bubble_with_handlers() {
        let mut h = host();
        let doc = browser_dom::parse_html(
            b"<!DOCTYPE html><html><head></head><body><div id=outer><p id=inner onclick=\"log.push('attr:' + event.type + ':' + this.id); return false\">x</p></div></body></html>",
        );
        h.lend_document(doc, false, Default::default());
        let s = |h: &mut ScriptHost, src: &str| h.eval_to_string(src).map_err(|e| e.to_string());

        // Classes and the Event object.
        assert_eq!(
            s(&mut h, "var e = new Event('ping', { bubbles: true, cancelable: true }); var c = new CustomEvent('note', { detail: { n: 1 } }); \
                       [e instanceof Event, c instanceof CustomEvent, c instanceof Event, e.type, e.bubbles, e.cancelable, e.composed, e.defaultPrevented, e.isTrusted, String(e.target), e.eventPhase, Event.AT_TARGET, e.BUBBLING_PHASE, \
                        c.detail.n, c.bubbles, typeof e.timeStamp, document instanceof EventTarget, document.body instanceof EventTarget, typeof window.addEventListener, typeof addEventListener, Object.getPrototypeOf(Node) === EventTarget].join('|')").as_deref(),
            Ok("\"true|true|true|ping|true|true|false|false|false|null|0|2|3|1|false|number|true|true|function|function|true\"")
        );
        assert_eq!(
            s(&mut h, "var errs = []; try { new Event() } catch (x) { errs.push(x.name) } try { Event('a') } catch (x) { errs.push(x.name) } try { document.dispatchEvent({}) } catch (x) { errs.push(x.name) } errs.join()").as_deref(),
            Ok("\"TypeError,TypeError,TypeError\"")
        );
        // Order: capture from window down, at the target, bubble up.
        assert_eq!(
            s(&mut h, "var log = []; var outer = document.getElementById('outer'), inner = document.getElementById('inner'); \
                       var tag = (name, opts) => function (ev) { log.push(name + ':' + ev.eventPhase + ':' + (ev.currentTarget === this) + ':' + (ev.target === inner)); }; \
                       window.addEventListener('ping', tag('w-c'), true); window.addEventListener('ping', tag('w')); \
                       document.addEventListener('ping', tag('d-c'), { capture: true }); document.addEventListener('ping', tag('d')); \
                       outer.addEventListener('ping', tag('o-c'), true); outer.addEventListener('ping', tag('o')); \
                       inner.addEventListener('ping', tag('i')); inner.addEventListener('ping', tag('i-c'), true); \
                       var r = inner.dispatchEvent(e); [r, e.eventPhase, String(e.currentTarget), e.target === inner, log.join(' ')].join('|')").as_deref(),
            Ok("\"true|0|null|true|w-c:1:true:true d-c:1:true:true o-c:1:true:true i:2:true:true i-c:2:true:true o:3:true:true d:3:true:true w:3:true:true\"")
        );
        // The onclick attribute handler runs for a click, at the target;
        // its `return false` cancels; the property replaces it.
        assert_eq!(
            s(&mut h, "log = []; var click = new Event('click', { cancelable: true }); var r2 = inner.dispatchEvent(click); \
                       var fromAttr = typeof inner.onclick; inner.onclick = function (ev) { log.push('prop:' + (this === inner)); }; var r3 = inner.dispatchEvent(new Event('click', { cancelable: true })); \
                       var before = typeof inner.onclick; inner.onclick = null; var r4 = inner.dispatchEvent(new Event('click', { cancelable: true })); \
                       inner.setAttribute('onclick', 'log.push(\"again:\" + event.type)'); inner.dispatchEvent(new Event('click')); inner.removeAttribute('onclick'); inner.dispatchEvent(new Event('click')); \
                       [r2, click.defaultPrevented, fromAttr, r3, before, String(inner.onclick), r4, log.join(' ')].join('|')").as_deref(),
            Ok("\"false|true|function|true|function|null|true|attr:click:inner prop:true again:click\"")
        );
        // No bubbling, stopPropagation, stopImmediatePropagation, once,
        // passive, duplicates, removal, handleEvent objects.
        assert_eq!(
            s(&mut h, "log = []; inner.dispatchEvent(new Event('ping')); var noBubble = log.join(' '); \
                       log = []; var stopper = ev => { ev.stopPropagation(); log.push('stop'); }; outer.addEventListener('ping', stopper); inner.dispatchEvent(new Event('ping', { bubbles: true })); var stopped = log.join(' '); outer.removeEventListener('ping', stopper); \
                       log = []; var first = ev => { ev.stopImmediatePropagation(); log.push('first'); }; var second = () => log.push('second'); inner.addEventListener('ping', first); inner.addEventListener('ping', second); inner.addEventListener('ping', second); \
                       inner.dispatchEvent(new Event('ping')); var immediate = log.join(' '); inner.removeEventListener('ping', first); inner.removeEventListener('ping', second); \
                       log = []; inner.addEventListener('ping', () => log.push('once'), { once: true }); inner.dispatchEvent(new Event('ping')); inner.dispatchEvent(new Event('ping')); var once = log.join(' '); \
                       var p = new Event('ping', { cancelable: true }); inner.addEventListener('ping', ev => ev.preventDefault(), { passive: true, once: true }); inner.dispatchEvent(p); var passive = p.defaultPrevented; \
                       var nc = new Event('ping'); inner.addEventListener('ping', ev => ev.preventDefault(), { once: true }); inner.dispatchEvent(nc); var notCancelable = nc.defaultPrevented; \
                       log = []; var obj = { handleEvent(ev) { log.push('handle:' + (this === obj) + ':' + ev.type); } }; inner.addEventListener('ping', obj); inner.dispatchEvent(new Event('ping')); inner.removeEventListener('ping', obj); inner.dispatchEvent(new Event('ping')); var handled = log.join(' '); \
                       [noBubble, stopped, immediate, once, passive, notCancelable, handled].join('|')").as_deref(),
            Ok("\"w-c:1:true:true d-c:1:true:true o-c:1:true:true i:2:true:true i-c:2:true:true|w-c:1:true:true d-c:1:true:true o-c:1:true:true i:2:true:true i-c:2:true:true o:3:true:true stop|w-c:1:true:true d-c:1:true:true o-c:1:true:true i:2:true:true i-c:2:true:true first|w-c:1:true:true d-c:1:true:true o-c:1:true:true i:2:true:true i-c:2:true:true once w-c:1:true:true d-c:1:true:true o-c:1:true:true i:2:true:true i-c:2:true:true|false|false|w-c:1:true:true d-c:1:true:true o-c:1:true:true i:2:true:true i-c:2:true:true handle:true:ping w-c:1:true:true d-c:1:true:true o-c:1:true:true i:2:true:true i-c:2:true:true\"")
        );
        // A throwing listener is reported and the others still run; a
        // listener removed by an earlier one does not run; dispatching a
        // dispatching event is refused; composedPath.
        assert_eq!(
            s(&mut h, "log = []; var later = () => log.push('later'); var remover = () => { inner.removeEventListener('ping', later); throw new Error('boom'); }; \
                       inner.addEventListener('ping', remover, { once: true }); inner.addEventListener('ping', later); inner.addEventListener('ping', () => log.push('after'), { once: true }); \
                       var path = []; var again = ''; inner.addEventListener('ping', ev => { path = ev.composedPath().map(n => n === window ? 'window' : n === document ? 'document' : n.id); try { inner.dispatchEvent(ev) } catch (x) { again = x.name } }, { once: true }); \
                       inner.dispatchEvent(new Event('ping')); inner.removeEventListener('ping', later); [log.join(' '), path.join('>'), again].join('|')").as_deref(),
            Ok("\"w-c:1:true:true d-c:1:true:true o-c:1:true:true i:2:true:true i-c:2:true:true after|inner>outer>>>document>window|InvalidStateError\"")
        );
        let l = lines(&mut h);
        assert_eq!(l.len(), 1, "{l:?}");
        assert!(l[0].contains("boom"), "{}", l[0]);
        // A plain EventTarget, and window as a target with on* handlers.
        assert_eq!(
            s(&mut h, "log = []; var t = new EventTarget(); t.addEventListener('x', ev => log.push('plain:' + (ev.target === t) + ':' + (ev.currentTarget === t))); t.dispatchEvent(new Event('x')); \
                       window.onload = () => log.push('onload'); onresize = ev => log.push('resize:' + (this === window)); window.dispatchEvent(new Event('load')); dispatchEvent(new Event('resize')); \
                       document.onreadystatechange = () => log.push('rsc'); document.dispatchEvent(new Event('readystatechange')); \
                       [log.join(' '), typeof window.onload, String(window.onclick), t instanceof EventTarget].join('|')").as_deref(),
            Ok("\"plain:true:true onload resize:true rsc|function|null|true\"")
        );
    }

    #[test]
    fn ui_event_classes_construct_and_carry_what_the_tab_gives_them() {
        let mut h = host();
        let doc = browser_dom::parse_html(
            b"<!DOCTYPE html><html><head></head><body><div id=d><p id=p>x</p></div></body></html>",
        );
        let body = doc.body().expect("body");
        let p = doc
            .descendants(doc.root())
            .find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some("p")))
            .expect("p");
        h.lend_document(doc, false, Default::default());
        let s = |h: &mut ScriptHost, src: &str| h.eval_to_string(src).map_err(|e| e.to_string());

        // The chain and the constructors' init dictionaries.
        assert_eq!(
            s(&mut h, "var m = new MouseEvent('click', { bubbles: true, cancelable: true, clientX: 10, clientY: 20, screenX: 110, button: 2, buttons: 2, ctrlKey: true, detail: 2, relatedTarget: document.body, view: window }); \
                       [m instanceof MouseEvent, m instanceof UIEvent, m instanceof Event, Object.getPrototypeOf(WheelEvent) === MouseEvent, Object.getPrototypeOf(UIEvent) === Event, m.type, m.bubbles, \
                        m.clientX, m.clientY, m.x, m.pageX, m.offsetY, m.screenX, m.screenY, m.button, m.buttons, m.ctrlKey, m.shiftKey, m.getModifierState('Control'), m.getModifierState('Shift'), \
                        m.detail, m.relatedTarget === document.body, m.view === window, m.which, m.isTrusted].join('|')").as_deref(),
            Ok("\"true|true|true|true|true|click|true|10|20|10|10|20|110|0|2|2|true|false|true|false|2|true|true|3|false\"")
        );
        assert_eq!(
            s(&mut h, "var k = new KeyboardEvent('keydown', { key: 'a', code: 'KeyA', shiftKey: true, repeat: true }); var kp = new KeyboardEvent('keypress', { key: 'a' }); var ke = new KeyboardEvent('keydown', { key: 'Enter' }); \
                       [k instanceof KeyboardEvent, k instanceof UIEvent, k.key, k.code, k.shiftKey, k.repeat, k.keyCode, k.which, k.charCode, kp.charCode, kp.which, ke.keyCode, k.location, k.isComposing, String(k.view), new KeyboardEvent('x').key === '', KeyboardEvent.DOM_KEY_LOCATION_NUMPAD].join('|')").as_deref(),
            Ok("\"true|true|a|KeyA|true|true|65|65|0|97|97|13|0|false|null|true|3\"")
        );
        assert_eq!(
            s(&mut h, "var w = new WheelEvent('wheel', { deltaY: -3, deltaMode: WheelEvent.DOM_DELTA_LINE, clientX: 1 }); var i = new InputEvent('input', { data: 'ab', inputType: 'insertText' }); var i2 = new InputEvent('beforeinput'); \
                       var f = new FocusEvent('focus', { relatedTarget: document.getElementById('p') }); var u = new UIEvent('resize', { detail: 7, view: window }); \
                       [w instanceof MouseEvent, w.deltaX, w.deltaY, w.deltaZ, w.deltaMode, w.DOM_DELTA_PAGE, w.clientX, i instanceof UIEvent, i.data, i.inputType, String(i2.data), i2.inputType, f instanceof FocusEvent, f.relatedTarget.id, u.detail, u.view === window, String(new UIEvent('x').view)].join('|')").as_deref(),
            Ok("\"true|0|-3|0|1|2|1|true|ab|insertText|null||true|p|7|true|null\"")
        );
        // Constructor errors; a script-made event dispatched through the tree.
        assert_eq!(
            s(&mut h, "var errs = []; try { new MouseEvent() } catch (x) { errs.push(x.name) } try { KeyboardEvent('a') } catch (x) { errs.push(x.name) } \
                       var seen = ''; document.getElementById('d').addEventListener('click', ev => { seen = ev.clientX + ':' + ev.target.id + ':' + (ev instanceof MouseEvent); ev.preventDefault(); }); \
                       var r = document.getElementById('p').dispatchEvent(m); [errs.join(), seen, r, m.defaultPrevented].join('|')").as_deref(),
            Ok("\"TypeError,TypeError|10:p:true|false|true\"")
        );
        // Trusted events from the host carry what the tab gives them.
        s(&mut h, "var t = []; document.getElementById('p').onmousemove = ev => t.push(ev.type, ev.isTrusted, ev.pageX, ev.offsetX, ev.buttons, ev.relatedTarget === document.body, ev.view === window, ev instanceof MouseEvent); \
                   document.onkeydown = ev => { t.push(ev.key, ev.code, ev.keyCode, ev.ctrlKey, ev.metaKey, ev instanceof KeyboardEvent, ev.target === document); ev.preventDefault(); }")
            .expect("listeners");
        assert!(h.has_listeners("mousemove") && h.has_listeners("keydown") && !h.has_listeners("mousedown"));
        let proceed = h.fire_ui_event(
            EventTargetRef::Node(p),
            "mousemove",
            UiEventInit {
                class: UiClass::Mouse,
                bubbles: true,
                cancelable: true,
                client_x: 5.0,
                page_x: 105.0,
                offset_x: 2.0,
                buttons: 1,
                related_target: Some(EventTargetRef::Node(body)),
                ..UiEventInit::default()
            },
        );
        assert!(proceed);
        let proceed = h.fire_ui_event(
            EventTargetRef::Document,
            "keydown",
            UiEventInit {
                class: UiClass::Keyboard,
                bubbles: true,
                cancelable: true,
                key: "Enter".into(),
                code: "Enter".into(),
                ctrl: true,
                ..UiEventInit::default()
            },
        );
        assert!(!proceed, "preventDefault in a listener holds the default back");
        assert_eq!(
            s(&mut h, "t.join('|')").as_deref(),
            Ok("\"mousemove|true|105|2|1|true|true|true|Enter|Enter|13|true|false|true|true\"")
        );
        // PointerEvent, and the capture methods on Element.
        assert_eq!(
            s(&mut h, "var pe = new PointerEvent('pointerdown', { pointerId: 7, pointerType: 'pen', pressure: 0.3, isPrimary: true, clientX: 2, movementX: 4, button: 1 }); \
                       [pe instanceof PointerEvent, pe instanceof MouseEvent, pe.pointerId, pe.pointerType, pe.pressure, pe.isPrimary, pe.width, pe.height, pe.tiltX, pe.twist, pe.clientX, pe.movementX, pe.button, \
                        pe.getCoalescedEvents().length, pe.getPredictedEvents().length, new PointerEvent('x').pointerId, new PointerEvent('x').pointerType === '', Math.round(pe.altitudeAngle * 100), \
                        typeof document.body.setPointerCapture, typeof document.setPointerCapture].join('|')").as_deref(),
            Ok("\"true|true|7|pen|0.3|true|1|1|0|0|2|4|1|0|0|0|true|157|function|undefined\"")
        );
        // Without a lent view: the rectangle and media classes exist,
        // geometry reads as nothing rendered.
        assert_eq!(
            s(&mut h, "var me = new MediaQueryListEvent('change', { media: 'print', matches: true }); var m = matchMedia(' (min-width: 1px) '); \
                       [me.media, me.matches, me instanceof Event, m instanceof MediaQueryList, m instanceof EventTarget, m.media, m.matches, typeof m.addListener, \
                        typeof visualViewport.addEventListener, visualViewport.scale, document.body.offsetWidth, document.body.getBoundingClientRect().width, document.body.getClientRects().length, \
                        String(document.body.offsetParent), innerWidth, typeof screen.width].join('|')").as_deref(),
            Ok("\"print|true|true|true|true|(min-width: 1px)|false|function|function|1|0|0|0|null|0|number\"")
        );
        assert_eq!(
            s(&mut h, "var ce = new CompositionEvent('compositionstart', { data: 'x' }); \
                       [ce instanceof CompositionEvent, ce instanceof UIEvent, ce.data, new CompositionEvent('y').data === '', String(document.body.oncompositionstart)].join('|')").as_deref(),
            Ok("\"true|true|x|true|null\"")
        );
        // `body`'s window handlers are `window`'s: the property both
        // ways, and the content attribute compiled on first dispatch.
        assert_eq!(
            s(&mut h, "var f = () => t.push('load'); document.body.onload = f; var u = []; \
                       u.push(window.onload === f, document.body.onload === f, String(document.body.onclick)); \
                       document.body.setAttribute('onresize', \"t.push('resize:' + (this === window))\"); t = []; window.dispatchEvent(new Event('resize')); \
                       u.push(typeof window.onresize, document.body.onresize === window.onresize); \
                       window.onresize = null; window.dispatchEvent(new Event('resize')); u.push(t.join()); u.join('|')").as_deref(),
            Ok("\"true|true|null|function|true|resize:true\"")
        );
    }

    #[test]
    fn a_script_is_a_task_and_its_microtasks_run_after_it_in_order() {
        let mut h = host();
        h.run_script(
            "var order = []; \
             Promise.resolve().then(() => { order.push('then1'); return 1; }).then(() => order.push('then3')); \
             queueMicrotask(() => order.push('micro2')); \
             order.push('sync'); \
             console.log('logged', 1, 'two');",
        );
        assert_eq!(
            h.eval_to_string("order.join(',')").as_deref(),
            Ok("\"sync,then1,micro2,then3\"")
        );
        assert_eq!(lines(&mut h), vec!["logged 1 two".to_owned()]);
    }

    #[test]
    fn errors_are_reported_and_the_queue_goes_on() {
        let mut h = host();
        // A throw inside a reaction rejects the derived promise: nothing
        // handles it, so it is reported (Chrome's `Uncaught (in promise)`),
        // and the next job still runs.
        h.run_script("var seen = []; Promise.resolve().then(() => { throw new Error('in job'); }); Promise.resolve().then(() => seen.push('after'));");
        h.run_script("nonsense(");
        h.run_script("seen.push('next script'); throw new TypeError('top');");
        assert_eq!(h.eval_to_string("seen.join(',')").as_deref(), Ok("\"after,next script\""));
        let l = lines(&mut h);
        assert_eq!(l.len(), 3, "{l:?}");
        assert!(l[0].starts_with("Uncaught (in promise) Error: in job"), "{}", l[0]);
        assert!(l[1].starts_with("Uncaught SyntaxError"), "{}", l[1]);
        assert!(l[2].contains("TypeError: top"), "{}", l[2]);
        // A timer callback that throws is reported and the queue goes on.
        h.run_script("setTimeout(() => { throw new RangeError('timer'); }, 0); setTimeout(() => seen.push('still'), 0);");
        std::thread::sleep(Duration::from_millis(2));
        h.run_timers(Instant::now());
        assert_eq!(h.eval_to_string("seen.join(',')").as_deref(), Ok("\"after,next script,still\""));
        let l = lines(&mut h);
        assert_eq!(l.len(), 1, "{l:?}");
        assert!(l[0].contains("RangeError: timer"), "{}", l[0]);
    }

    #[test]
    fn timers_run_when_due_intervals_repeat_and_clear() {
        let mut h = host();
        assert!(h.next_wake().is_none());
        h.run_script(
            "var hits = []; \
             setTimeout(() => hits.push('timeout'), 10); \
             var iv = setInterval(() => { hits.push('tick'); if (hits.filter(x => x === 'tick').length === 2) clearInterval(iv); }, 5); \
             var dead = setTimeout(() => hits.push('never'), 1); clearTimeout(dead);",
        );
        let start = Instant::now();
        let wake = h.next_wake().expect("a timer is armed");
        assert!(wake <= start + Duration::from_millis(11));
        assert!(!h.run_timers(start), "nothing due yet");
        std::thread::sleep(Duration::from_millis(15));
        assert!(h.run_timers(Instant::now()));
        assert_eq!(h.eval_to_string("hits.join(',')").as_deref(), Ok("\"tick,timeout\""));
        std::thread::sleep(Duration::from_millis(8));
        assert!(h.run_timers(Instant::now()));
        assert_eq!(h.eval_to_string("hits.join(',')").as_deref(), Ok("\"tick,timeout,tick\""));
        assert!(h.next_wake().is_none(), "the interval cleared itself");
        std::thread::sleep(Duration::from_millis(8));
        assert!(!h.run_timers(Instant::now()));
        // A timer callback is a task: its microtasks run right after it.
        h.run_script("var t = []; setTimeout(() => { Promise.resolve().then(() => t.push('micro')); t.push('cb'); }, 0); setTimeout(() => t.push('cb2'), 0);");
        std::thread::sleep(Duration::from_millis(2));
        h.run_timers(Instant::now());
        assert_eq!(h.eval_to_string("t.join(',')").as_deref(), Ok("\"cb,micro,cb2\""));
    }

    #[test]
    fn animation_frames_run_per_frame_and_cancel() {
        let mut h = host();
        assert!(!h.has_frame_callbacks());
        h.run_script(
            "var frames = []; \
             function step(t) { frames.push(t); requestAnimationFrame(step); } \
             requestAnimationFrame(step); \
             var extra = requestAnimationFrame(() => frames.push('extra')); \
             cancelAnimationFrame(extra); \
             requestAnimationFrame(() => Promise.resolve().then(() => frames.push('micro')));",
        );
        assert!(h.has_frame_callbacks());
        assert!(h.run_animation_frames(16.5));
        assert_eq!(h.eval_to_string("frames.join(',')").as_deref(), Ok("\"16.5,micro\""));
        assert!(h.has_frame_callbacks(), "step asked for another frame");
        assert!(h.run_animation_frames(33.0));
        assert_eq!(h.eval_to_string("frames.length").as_deref(), Ok("3"));
        // Cancelling an unknown id is harmless; `step` keeps the loop alive.
        h.run_script("cancelAnimationFrame(2000); frames = [];");
        assert!(h.run_animation_frames(50.0));
        assert_eq!(h.eval_to_string("frames.join(',')").as_deref(), Ok("\"50\""));
    }

    #[test]
    fn module_graphs_load_in_rounds_through_the_map() {
        let mut h = host();
        let main = url("https://example.test/app/main.js");
        let a = url("https://example.test/app/a.js");
        let b = url("https://cdn.test/b.js");
        let c = url("https://example.test/c.js");
        let mut root = h
            .parse_module(
                "import { a } from './a.js'; import b from 'https://cdn.test/b.js'; console.log('root', a, b); export const done = true;",
                &main,
                true,
                browser_ipc_types::ReferrerPolicy::Origin,
            )
            .expect("parses");
        assert!(!root.is_ready());
        // Round one: both direct imports are missing.
        let ModuleProgress::Fetch(urls) = h.poll_module(&mut root) else {
            panic!("expected a fetch round")
        };
        assert_eq!(urls.len(), 2, "{urls:?}");
        // Each with its importer as referrer and the root's policy.
        let fetch = |u: &Url, from: &Url| ModuleFetch { url: u.clone(), referrer: Some(from.clone()), policy: browser_ipc_types::ReferrerPolicy::Origin };
        assert!(urls.contains(&fetch(&a, &main)) && urls.contains(&fetch(&b, &main)), "{urls:?}");
        let urls: Vec<Url> = urls.into_iter().map(|m| m.url).collect();
        assert!(urls.contains(&a) && urls.contains(&b), "{urls:?}");
        // Round two: `a` is in and wants `c`; `b` is still missing.
        h.module_fetched(a.clone(), Ok("import { c } from '../c.js'; export const a = c + 1;".to_owned()));
        let ModuleProgress::Fetch(urls) = h.poll_module(&mut root) else {
            panic!("expected a second fetch round")
        };
        // `c` is `a`'s import: `a` is its referrer, the policy inherited.
        assert!(urls.contains(&fetch(&c, &a)), "{urls:?}");
        let urls: Vec<Url> = urls.into_iter().map(|m| m.url).collect();
        assert!(urls.contains(&c) && urls.contains(&b), "{urls:?}");
        assert!(!urls.contains(&a), "{urls:?}");
        h.module_fetched(b.clone(), Ok("export default 'B';".to_owned()));
        h.module_fetched(c.clone(), Ok("export const c = 41;".to_owned()));
        // A second answer for a URL is ignored.
        h.module_fetched(c.clone(), Ok("export const c = 'wrong';".to_owned()));
        assert_eq!(h.poll_module(&mut root), ModuleProgress::Ready);
        assert!(root.is_ready());
        h.run_module(root);
        assert_eq!(lines(&mut h), vec!["root 42 B".to_owned()]);

        // A classic script can import the registered module dynamically;
        // its specifier resolves against the document URL.
        h.run_script("import('./main.js').then(m => console.log('dyn', m.done), e => console.log('dyn failed', String(e)));");
        assert_eq!(lines(&mut h), vec!["dyn true".to_owned()]);

        // A bare specifier does not resolve.
        let mut bare = h
            .parse_module("import x from 'lodash';", &url("https://example.test/app/bare.js"), false, browser_ipc_types::ReferrerPolicy::Empty)
            .expect("parses");
        let ModuleProgress::Failed(why) = h.poll_module(&mut bare) else {
            panic!("bare specifier must fail")
        };
        assert!(why.contains("Failed to resolve module specifier \"lodash\""), "{why}");

        // A fetch that failed fails the importer with the reason.
        let gone = url("https://example.test/app/gone.js");
        let mut importer = h
            .parse_module("import './gone.js';", &url("https://example.test/app/i.js"), false, browser_ipc_types::ReferrerPolicy::Empty)
            .expect("parses");
        assert_eq!(
            h.poll_module(&mut importer),
            ModuleProgress::Fetch(vec![ModuleFetch {
                url: gone.clone(),
                referrer: Some(url("https://example.test/app/i.js")),
                policy: browser_ipc_types::ReferrerPolicy::Empty,
            }])
        );
        h.module_fetched(gone, Err("HTTP 404".to_owned()));
        let ModuleProgress::Failed(why) = h.poll_module(&mut importer) else {
            panic!("failed fetch must fail the graph")
        };
        assert!(why.contains("HTTP 404"), "{why}");

        // A dependency that does not parse fails the graph with the
        // syntax error; a root that does not parse fails at once.
        let broken = url("https://example.test/app/broken.js");
        let mut importer = h
            .parse_module("import './broken.js';", &url("https://example.test/app/j.js"), false, browser_ipc_types::ReferrerPolicy::Empty)
            .expect("parses");
        assert!(matches!(h.poll_module(&mut importer), ModuleProgress::Fetch(_)));
        h.module_fetched(broken, Ok("export {".to_owned()));
        let ModuleProgress::Failed(why) = h.poll_module(&mut importer) else {
            panic!("broken dependency must fail the graph")
        };
        assert!(why.contains("SyntaxError") && why.contains("broken.js"), "{why}");
        let err = h
            .parse_module("import {", &url("https://example.test/app/k.js"), false, browser_ipc_types::ReferrerPolicy::Empty)
            .map(|_| ())
            .expect_err("syntax error");
        assert!(err.contains("SyntaxError"), "{err}");

        // A throw at the top level of a module is reported.
        let mut thrower = h
            .parse_module("throw new RangeError('boom')", &url("https://example.test/app/t.js"), false, browser_ipc_types::ReferrerPolicy::Empty)
            .expect("parses");
        assert_eq!(h.poll_module(&mut thrower), ModuleProgress::Ready);
        h.run_module(thrower);
        let l = lines(&mut h);
        assert_eq!(l.len(), 1, "{l:?}");
        assert!(l[0].contains("RangeError: boom"), "{l:?}");
    }

    /// Web messaging, after WPT's `webmessaging/` tests: run `setup`,
    /// then every task that is due, and give what the page logged in `L`.
    fn message_step(h: &mut ScriptHost, setup: &str) -> String {
        if let Err(err) = h.eval_to_string(setup) {
            return format!("threw {err}");
        }
        for _ in 0..5000 {
            if !h.run_timers(Instant::now()) {
                break;
            }
        }
        h.eval_to_string("L.splice(0).join('|')").unwrap_or_else(|e| format!("threw {e}")).trim_matches('"').to_owned()
    }

    #[test]
    fn element_interfaces_reflect_validate_select_and_edit() {
        let mut h = host();
        h.lend_document(
            browser_dom::parse_html(
                b"<!DOCTYPE html><body><form id=f action=/go><input id=i name=n required maxlength=5 value=hello><input id=num type=number min=2 max=10 step=3 value=4>\
                  <input id=dt type=date value=2024-02-29><input id=em type=email value=bad><input id=pat pattern='[a-c]+' value=abd>\
                  <input id=r1 type=radio name=g required><input id=r2 type=radio name=g>\
                  <select id=s required><option value=''>pick<option value=a>A<option value=b selected>B</select><textarea id=ta rows=0 cols=x>text</textarea>\
                  <button id=b>go</button><label id=l for=i>L</label><label id=l2><input id=h type=hidden><input id=inner></label></form>\
                  <table id=t><tr id=r><td>1<th>2</table><a id=a rel='noopener x' href=/p>a</a><link id=k rel=stylesheet href=s.css as=Style>\
                  <iframe id=fr sandbox='allow-scripts' src=/frame></iframe><dialog id=dg></dialog><meter id=me min=0 max=10 value=20></meter>\
                  <progress id=pr value=3 max=4></progress><details id=de open></details><ol id=ol reversed><li><li></ol></body>",
            ),
            false,
            Default::default(),
        );
        let mut s = |src: &str| message_step(&mut h, src);
        s("var L = []; function t(f) { try { f(); return 'ok' } catch (e) { return e.name } } var $ = id => document.getElementById(id);");
        // The reflecting members, each by its kind.
        assert_eq!(
            s("L.push($('i').type, $('i').name, $('i').required, $('i').maxLength, $('i').minLength, $('i').defaultValue, $('i').size, $('num').type, $('f').action, $('f').method, \
                   $('f').enctype, $('f').noValidate, $('ta').rows, $('ta').cols, $('ta').type, $('s').type, $('b').type, $('b').formAction, $('k').as, $('k').href, $('fr').src, \
                   String($('k').crossOrigin), $('de').open, $('ol').start, $('l').htmlFor)"),
            "text|n|true|5|-1|hello|20|number|https://example.test/go|get|application/x-www-form-urlencoded|false|2|20|textarea|select-one|submit|https://example.test/app/|style|\
             https://example.test/app/s.css|https://example.test/frame|null|true|2|i"
        );
        assert_eq!(
            s("$('i').maxLength = 3; $('ta').rows = 0; $('i').type = 'EMAIL'; \
               L.push($('i').getAttribute('maxlength'), $('ta').getAttribute('rows'), $('i').type, $('i').getAttribute('type'), t(() => { $('i').maxLength = -1 }), t(() => { $('i').size = 0 }), \
                   ($('b').disabled = true, $('b').hasAttribute('disabled')), t(() => Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'required').get.call($('ta'))), \
                   Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'required').get.name); $('b').disabled = false; $('i').type = 'text'"),
            "3|2|email|EMAIL|IndexSizeError|IndexSizeError|true|TypeError|get required"
        );
        // The token lists over other attributes than `class`.
        assert_eq!(
            s("var rl = $('a').relList; L.push(rl.length, rl.supports('noopener'), rl.supports('x'), rl === $('a').relList, $('fr').sandbox.value, t(() => $('fr').sandbox.supports('allow-forms')), \
                   [...rl.values()].join(' '), t(() => document.body.classList.supports('a')), $('k').relList.supports('preload'), $('k').sizes.length); rl.add('opener'); L.push($('a').getAttribute('rel'))"),
            "2|true|false|true|allow-scripts|ok|noopener x|TypeError|true|0|noopener x opener"
        );
        // Constraint validation.
        assert_eq!(
            s("var i = $('i'), v = i.validity; L.push(v instanceof ValidityState, v === i.validity, v.valid, v.tooLong, i.willValidate); \
               i.value = ''; L.push(v.valueMissing, v.valid, i.validationMessage, i.checkValidity()); \
               var num = $('num'); L.push(num.validity.stepMismatch, num.valueAsNumber, (num.stepUp(), num.value), (num.stepUp(5), num.value), (num.stepDown(), num.value), (num.valueAsNumber = 1, num.validity.rangeUnderflow)); \
               L.push($('em').validity.typeMismatch, $('em').validationMessage, $('pat').validity.patternMismatch, ($('pat').value = 'abc', $('pat').validity.patternMismatch)); \
               L.push($('r2').validity.valueMissing, ($('r2').checked = true, $('r1').validity.valueMissing), $('s').validity.valid, ($('s').selectedIndex = 0, $('s').validity.valueMissing)); \
               var b = $('b'); b.setCustomValidity('no'); L.push(b.validity.customError, b.validationMessage, b.checkValidity(), (b.setCustomValidity(''), b.validity.valid), $('h').willValidate); \
               var inv = []; $('f').addEventListener('invalid', e => inv.push(e.target.id), true); L.push($('f').checkValidity(), inv.join()); \
               var sub = 0; $('f').addEventListener('submit', e => { sub++; e.preventDefault() }); $('f').requestSubmit(); L.push(sub, document.activeElement.id); \
               $('f').noValidate = true; $('f').requestSubmit(); L.push(sub)"),
            "true|true|true|false|true|true|false|Please fill out this field.|false|true|4|5|8|5|true|true|Please enter an email address.|true|false|true|false|true|true|\
             true|no|false|true|false|false|i,num,em,s|0|i|1"
        );
        // Numbers and dates.
        assert_eq!(
            s("var dt = $('dt'); L.push(dt.valueAsNumber, dt.valueAsDate.toISOString(), (dt.valueAsDate = new Date(Date.UTC(2025, 0, 5)), dt.value), (dt.stepUp(), dt.value), \
                   t(() => { $('i').valueAsNumber = 1 }), $('i').valueAsNumber); \
               var w = document.createElement('input'); w.type = 'week'; w.value = '2024-W01'; L.push(w.valueAsNumber, (w.stepUp(52), w.value)); \
               var m = document.createElement('input'); m.type = 'month'; m.value = '2024-03'; L.push(m.valueAsNumber); \
               var tm = document.createElement('input'); tm.type = 'time'; tm.value = '12:30'; L.push(tm.valueAsNumber, (tm.valueAsNumber = 3723000, tm.value))"),
            "1709164800000|2024-02-29T00:00:00.000Z|2025-01-05|2025-01-06|InvalidStateError|NaN|1704067200000|2025-W01|650|45000000|01:02:03"
        );
        // The text selection.
        assert_eq!(
            s("var ta = $('ta'); ta.onselect = () => L.push('select'); L.push(ta.selectionStart, ta.selectionEnd, ta.selectionDirection); \
               ta.setSelectionRange(1, 3, 'backward'); L.push(ta.selectionStart, ta.selectionEnd, ta.selectionDirection); \
               ta.setRangeText('XY'); L.push(ta.value, ta.selectionStart, ta.selectionEnd); ta.setRangeText('Q', 0, 1, 'end'); L.push(ta.value, ta.selectionStart, ta.selectionEnd); \
               ta.value = 'abc'; L.push(ta.selectionStart, ta.selectionEnd, String($('num').selectionStart), t(() => $('num').setSelectionRange(0, 1)), ta.defaultValue, ta.textLength)"),
            "0|0|none|1|3|backward|tXYt|1|3|QXYt|1|1|3|3|null|InvalidStateError|text|3|select|select|select"
        );
        let selection = h.take_text_selection().expect("the tab is told");
        assert_eq!((selection.start, selection.end, selection.backward), (3, 3, false));
        let mut s = |src: &str| message_step(&mut h, src);
        // Tables.
        assert_eq!(
            s("var tb = $('t'); L.push(tb.rows.length, tb.tBodies.length, $('r').cells.length, $('r').rowIndex, $('r').sectionRowIndex, $('r').cells[1].cellIndex, tb.rows === tb.rows); \
               var th = tb.createTHead(), nr = tb.insertRow(), c = nr.insertCell(0); tb.createCaption(); \
               L.push(tb.firstChild.localName, tb.tHead === th, th === tb.createTHead(), tb.rows.length, nr.parentNode.localName, nr.rowIndex, c.localName, t(() => tb.insertRow(9)), \
                   t(() => tb.deleteRow(-2)), $('r').cells[0].colSpan, ($('r').cells[0].colSpan = 5000, $('r').cells[0].getAttribute('colspan')), $('r').cells[0].colSpan, \
                   (tb.deleteRow(0), tb.rows.length), tb.insertRow.toString().includes('native code'))"),
            "1|1|2|0|0|1|true|caption|true|true|2|tbody|1|td|IndexSizeError|IndexSizeError|1|5000|1000|1|true"
        );
        // Select, option, label, dialog, meter, progress and the rest.
        assert_eq!(
            s("var se = $('s'); L.push(se.selectedOptions.length, se.item(1).value, String(se.namedItem('zz')), se.options[1].index, se.options[1].text, se.options[1].label, se.labels.length, \
                   $('i').labels.length, $('i').labels[0] === $('l'), $('i').labels instanceof NodeList, String($('h').labels), $('l').control === $('i'), $('l').form === $('f'), $('l2').control.id); \
               se.add(new Option('C', 'c')); L.push(se.options.length); se.length = 2; L.push(se.length, (se.remove(0), se.options[0].value)); \
               var dg = $('dg'); dg.onclose = () => L.push('closed:' + dg.returnValue); dg.show(); L.push(dg.open, t(() => dg.showModal())); dg.close('r'); L.push(dg.open, dg.returnValue); \
               L.push($('me').value, $('me').max, $('me').low, $('me').optimum, $('pr').position, $('pr').max, $('pr').labels.length, t(() => { $('me').value = NaN })); \
               L.push(new Audio('/x.mp3').getAttribute('preload'), new Audio().localName, $('de').open, ($('de').open = false, $('de').hasAttribute('open')), \
                   document.createElement('canvas').width, t(() => $('i').showPicker()))"),
            "1|a|null|1|A|A|0|1|true|true|null|true|true|inner|4|2|a|true|InvalidStateError|false|r|10|10|0|5|0.75|4|0|TypeError|auto|audio|true|false|300|NotAllowedError|closed:r"
        );
    }

    #[test]
    fn form_collections_have_their_interfaces() {
        let mut h = host();
        h.lend_document(
            browser_dom::parse_html(
                b"<!DOCTYPE html><body><form id=f><input id=a name=g type=radio value=x><input id=b name=g type=radio><input id=c name=solo>\
                  <fieldset id=fs><input name=q><input id=q></fieldset></form><select id=s><option id=o1 value=1>1<option name=o2 value=2>2</select>\
                  <meter id=me></meter><form id=f2><input id=x1 name=action><input id=x2 name=dup><input name=dup><img id=pic name=shot></form></body>",
            ),
            false,
            Default::default(),
        );
        let mut s = |src: &str| message_step(&mut h, src);
        s("var L = []; function t(f) { try { f(); return 'ok' } catch (e) { return e.name } } var $ = id => document.getElementById(id);");
        // HTMLFormControlsCollection and RadioNodeList.
        assert_eq!(
            s("var f = $('f'), E = f.elements, r = E.g; \
               L.push(E instanceof HTMLFormControlsCollection, E instanceof HTMLCollection, Object.prototype.toString.call(E), r instanceof RadioNodeList, r instanceof NodeList, r.length, \
                   r.value === '', ($('b').checked = true, r.value), (r.value = 'x', $('a').checked), r.value, (r.value = 'on', $('b').checked), E.namedItem('solo') === $('c'), \
                   String(E.namedItem('zz')), t(() => E.namedItem()), f.g instanceof RadioNodeList, HTMLCollection.prototype.namedItem.call(E, 'g') === $('a'), \
                   $('fs').elements instanceof HTMLFormControlsCollection, $('fs').elements.q.length, E.q instanceof RadioNodeList, ($('b').removeAttribute('name'), r.length), E.g === $('a'), \
                   t(() => Object.getOwnPropertyDescriptor(RadioNodeList.prototype, 'value').get.call(E)))"),
            "true|true|[object HTMLFormControlsCollection]|true|true|2|true|on|true|x|true|true|null|TypeError|true|true|true|2|true|1|true|TypeError"
        );
        // HTMLOptionsCollection, and a scripted member's message.
        assert_eq!(
            s("var se = $('s'), O = se.options; \
               L.push(O instanceof HTMLOptionsCollection, O === se.options, O.length, (O.length = 4, se.length), (O[5] = new Option('n', 'n'), se.length), O[4].value === '', O[5].value, \
                   (O[0] = null, se.length), O[0].value, (O.add(new Option('z', 'z'), 0), O[0].value), (O.remove(0), O[0].value), (O.selectedIndex = 1, se.selectedIndex), O.o2.value, \
                   Object.getOwnPropertyDescriptor(O, 0).writable, delete O[0], t(() => { 'use strict'; O[0] = 5 }), t(() => { 'use strict'; E[0] = 5 }), \
                   t(() => HTMLOptionsCollection.prototype.add.call(E, new Option())), (O[0] = new Option('r', 'r'), O[0].value), se.length, t(() => O.add(new Option(), document.body)), \
                   (function () { try { $('me').value = NaN } catch (e) { return e.message } })())"),
            "true|true|2|4|6|true|n|5|2|z|2|1|2|true|false|TypeError|TypeError|TypeError|r|5|NotFoundError|\
             Failed to set the 'value' property on 'HTMLMeterElement': The provided double value is non-finite."
        );
        // The collections as legacy platform objects.
        assert_eq!(
            s("var NL = document.querySelectorAll('input'); \
               L.push(Object.getOwnPropertyNames(E).includes('length'), 'length' in E, Object.getOwnPropertyDescriptor(HTMLCollection.prototype, 'length').get.call(E), \
                   t(() => HTMLCollection.prototype.item.call(NL, 0)), t(() => NodeList.prototype.item.call(E, 0)), t(() => E.item()), E.item(1.9) === $('b'), E.item(-1) === null, \
                   Object.getOwnPropertyNames(E).includes('solo'), Object.keys(E).includes('solo'), (E.zz = 7, E.zz), Object.getOwnPropertyDescriptor(E, 'zz').value, \
                   (E.solo = 9, E.solo === $('c')), delete E.solo, delete E.zz, String(E.zz), t(() => Object.preventExtensions(E)), NodeList.prototype.forEach === Array.prototype.forEach, \
                   NodeList.prototype.propertyIsEnumerable('forEach'), [...NL].length, [...E].length, Object.getOwnPropertyDescriptor(E, 'solo').enumerable, 'solo' in E, 'nope' in E, \
                   t(() => { 'use strict'; E.solo = 1 }), Object.keys(NL).join(''), t(() => E.namedItem.call(NL, 'a')))"),
            "false|true|6|TypeError|TypeError|TypeError|true|true|true|false|7|7|true|false|true|undefined|TypeError|true|true|8|6|false|true|false|TypeError|01234567|TypeError"
        );
        // A form's indexed and named properties (over its own members,
        // with the past names map) and a select's indexed ones.
        assert_eq!(
            s("var f2 = $('f2'), x1 = $('x1'); \
               L.push(f2.action === x1, f2[0] === x1, f2.length, f2.dup instanceof RadioNodeList, f2.dup.length, f2.shot === $('pic'), 'action' in f2, \
                   Object.getOwnPropertyNames(f2).slice(0, 8).join(), Object.keys(f2).join(), f2.getAttribute('id'), (f2.action = '/z', f2.getAttribute('action')), \
                   (x1.name = 'other', f2.action === x1), f2.other === x1, (x1.remove(), typeof f2.action), String(f2.other), (f2.appendChild(x1), f2.other === x1), \
                   (f2.exp = 3, f2.exp), delete f2.other, t(() => { 'use strict'; f2[0] = 1 }), f2 === document.forms[1], f2 instanceof HTMLFormElement, \
                   se[0] === O[0], (se[0] = new Option('q', 'q'), se[0].value), se.length, Object.keys(se).length, t(() => Object.preventExtensions(se)), se.item(0) === se[0], \
                   $('s') === se, document.querySelector('select') === se)"),
            "true|true|3|true|2|true|true|0,1,2,x1,action,x2,dup,pic|0,1,2|f2|/z|true|true|string|undefined|true|3|false|TypeError|true|true|true|q|5|5|TypeError|true|true|true"
        );
    }

    #[test]
    fn message_channels_deliver_in_tasks_and_ports_transfer() {
        let mut h = host();
        h.lend_document(browser_dom::parse_html(b"<!DOCTYPE html><body><div id=d></div></body>"), false, Default::default());
        let mut s = |src: &str| message_step(&mut h, src);
        s("var L = []; function t(f) { try { f(); return 'ok' } catch (e) { return e.name } }");
        // A message is a task; the event's fields.
        assert_eq!(
            s("var c = new MessageChannel(); \
               c.port2.onmessage = function (e) { L.push([e.data, e instanceof MessageEvent, e.type, e.bubbles, e.cancelable, e.isTrusted, JSON.stringify(e.origin), \
                   e.source, JSON.stringify(e.lastEventId), e.ports.length, Object.isFrozen(e.ports), e.target === c.port2, e.currentTarget === c.port2, \
                   this === c.port2, e.ports === e.ports].join()) }; \
               c.port1.postMessage(1); L.push('sync')"),
            "sync|1,true,message,false,false,true,\\\"\\\",,\\\"\\\",0,true,true,true,true,true"
        );
        // A port is not started by a listener; `start()` delivers what waits.
        assert_eq!(s("var c = new MessageChannel(); c.port2.addEventListener('message', e => L.push('got' + e.data)); c.port1.postMessage(1); c.port1.postMessage(2)"), "");
        assert_eq!(s("c.port2.start(); c.port2.start(); L.push('started')"), "started|got1|got2");
        // Setting `onmessage` starts it, once, whatever is set.
        assert_eq!(
            s("var c = new MessageChannel(); c.port1.postMessage(1); c.port2.onmessage = function () { L.push('h1'); c.port2.onmessage = function () { L.push('h2') } }"),
            "h1"
        );
        assert_eq!(s("var c = new MessageChannel(); c.port2.addEventListener('message', e => L.push('l' + e.data)); c.port2.onmessage = null; c.port1.postMessage(5)"), "l5");
        // close(): nothing to or from a closed port; what is on its way arrives.
        assert_eq!(s("var c = new MessageChannel(); c.port1.onmessage = () => L.push('bad'); c.port1.close(); c.port2.postMessage('TEST')"), "");
        assert_eq!(s("var c = new MessageChannel(); c.port1.onmessage = () => L.push('bad'); c.port2.close(); c.port2.postMessage('TEST')"), "");
        assert_eq!(
            s("var c = new MessageChannel(); c.port1.onmessage = () => L.push('bad'); c.port1.close(); var c2 = new MessageChannel(); \
               c2.port1.onmessage = e => { L.push('c2'); e.ports[0].postMessage('TESTMSG') }; c2.port2.postMessage('TEST', [c.port2])"),
            "c2"
        );
        assert_eq!(s("var c = new MessageChannel(); c.port1.onmessage = e => L.push(e.data); c.port2.postMessage('TEST'); c.port2.close()"), "TEST");
        assert_eq!(
            s("var c = new MessageChannel(); c.port1.onmessage = e => { L.push(e.data); c.port1.close() }; c.port2.postMessage('TEST'); c.port2.postMessage('DONE')"),
            "TEST|DONE"
        );
        assert_eq!(
            s("var c1 = new MessageChannel(), c2 = new MessageChannel(); c1.port1.close(); L.push(t(() => c2.port1.postMessage(null, [c1.port1]))); \
               c2.port1.postMessage(null, [c1.port2]); L.push('ok')"),
            "DataCloneError|ok"
        );
        // A transferred port is a new object with the old one's messages.
        assert_eq!(
            s("var A = new MessageChannel(), B = new MessageChannel(), orig = B.port2; \
               A.port2.onmessage = function (e) { var p = e.ports[0]; L.push(e.data, p !== orig, p instanceof MessagePort, e.ports.length); p.onmessage = function (e) { L.push(e.data) } }; \
               A.port1.postMessage('ports', [orig]); B.port1.postMessage('ping')"),
            "ports|true|true|1|ping"
        );
        assert_eq!(
            s("var c1 = new MessageChannel(), c2 = new MessageChannel(), n = 0, sender; c1.port1.postMessage(1); \
               c2.port1.postMessage('transfer', [c1.port1]); c2.port1.postMessage('transfer', [c1.port2]); \
               c2.port2.onmessage = function (e) { if (n++ == 0) { sender = e.ports[0]; return } sender.postMessage(2); e.ports[0].onmessage = m => L.push(m.data); sender.postMessage(3) }"),
            "1|2|3"
        );
        assert_eq!(
            s("var c1 = new MessageChannel(), c2 = new MessageChannel(), c3 = new MessageChannel(); \
               c2.port2.onmessage = function (e) { c3.port1.onmessage = function (e) { e.ports[0].onmessage = m => L.push(m.data); c1.port2.postMessage('Fourth') }; \
                   c1.port2.postMessage('Second'); c1.port2.postMessage('Third'); c3.port2.postMessage('2', e.ports) }; \
               c1.port2.postMessage('First'); c2.port1.postMessage('1', [c1.port1])"),
            "First|Second|Third|Fourth"
        );
        assert_eq!(
            s("var c1 = new MessageChannel(), c2 = new MessageChannel(), c3 = new MessageChannel(); \
               c2.port2.onmessage = function (e) { e.ports[0].postMessage('Second'); e.ports[0].postMessage('Third'); \
                   c3.port1.onmessage = function (e) { e.ports[0].postMessage('Fourth') }; c3.port2.postMessage('2', e.ports) }; \
               c1.port1.postMessage('First'); c2.port1.postMessage('1', [c1.port1]); c1.port2.onmessage = m => L.push(m.data)"),
            "First|Second|Third|Fourth"
        );
        // What waits on a started port goes with it when it is transferred.
        assert_eq!(
            s("var c = new MessageChannel(); \
               onmessage = function (e) { if (e.data === 'ports') e.ports[0].onmessage = function (m) { L.push('new' + m.data); e.ports[0].postMessage(m.data) } }; \
               c.port1.onmessage = function (e) { L.push('old' + e.data); c.port2.postMessage(1); postMessage('ports', '*', [c.port1]) }; \
               c.port2.postMessage(0); c.port2.onmessage = function (e) { L.push('back' + e.data) }"),
            "old0|new1|back1"
        );
        // The old port is of no use on the sending side.
        assert_eq!(
            s("onmessage = null; var c = new MessageChannel(), d = new MessageChannel(); c.port2.onmessage = e => L.push('p2:' + e.data); \
               d.port1.postMessage(0, [c.port1]); c.port1.postMessage('dead'); c.port1.close(); c.port1.start(); c.port2.postMessage('x'); L.push('fine')"),
            "fine"
        );
        // What cannot be posted, and the overloads.
        assert_eq!(
            s("var c = new MessageChannel(), d = new MessageChannel(); \
               L.push(t(() => c.port1.postMessage(1, [c.port1])), t(() => c.port1.postMessage(1, [d.port1, d.port1])), t(() => c.port1.postMessage(d.port1)), \
                   t(() => c.port1.postMessage(window)), t(() => c.port1.postMessage(() => 1)), t(() => c.port1.postMessage()), t(() => c.port1.postMessage(1, 5)), \
                   t(() => c.port1.postMessage(1, {transfer: null})), t(() => c.port1.postMessage(1, null)), t(() => c.port1.postMessage(1, {})), \
                   t(() => c.port1.postMessage(1, undefined)), t(() => new MessagePort()), t(() => MessageChannel()), t(() => c.port1.postMessage(1, [{}])), \
                   t(() => c.port1.postMessage(1, [d.port1])), t(() => MessagePort.prototype.start.call({})))"),
            "DataCloneError|DataCloneError|DataCloneError|DataCloneError|DataCloneError|TypeError|TypeError|TypeError|ok|ok|ok|TypeError|TypeError|DataCloneError|ok|TypeError"
        );
        // A port posted through its own channel: the channel is lost.
        assert_eq!(
            s("var c = new MessageChannel(); c.port2.onmessage = () => L.push('bad'); c.port1.postMessage(1, [c.port2]); L.push(t(() => c.port1.postMessage(1, [c.port2])))"),
            "DataCloneError"
        );
        assert_eq!(
            s("var c = new MessageChannel(), ab = new ArrayBuffer(1); c.port2.onmessage = e => L.push(e.data.byteLength, ab.byteLength); c.port1.postMessage(ab, {transfer: [ab]})"),
            "1|0"
        );
        // `structuredClone` transfers a port too.
        assert_eq!(
            s("var c = new MessageChannel(), p = structuredClone(c.port1, {transfer: [c.port1]}); p.onmessage = e => L.push('sc' + e.data); c.port2.postMessage(9); \
               L.push(p !== c.port1, p instanceof MessagePort, t(() => structuredClone(c.port2)))"),
            "true|true|DataCloneError|sc9"
        );
        // Ports share one order; a timer is not starved by messages that answer each other.
        assert_eq!(
            s("var a = new MessageChannel(), b = new MessageChannel(); a.port2.addEventListener('message', e => L.push(e.data)); b.port2.onmessage = e => L.push(e.data); \
               a.port1.postMessage('m1'); b.port1.postMessage('m2'); a.port1.postMessage('m3'); a.port2.start(); setTimeout(() => L.push('timer'), 0)"),
            "m1|m2|m3|timer"
        );
        assert_eq!(
            s("var n = 0, stop = false, c = new MessageChannel(); c.port1.onmessage = () => { n++; if (!stop) c.port2.postMessage(0) }; c.port2.postMessage(0); \
               setTimeout(() => { stop = true; L.push('timeout', n < 1000) }, 0)"),
            "timeout|true"
        );
        // The interfaces.
        assert_eq!(
            s("var c = new MessageChannel(); \
               L.push(Object.keys(MessagePort.prototype).sort().join(), Object.prototype.toString.call(c.port1), Object.prototype.toString.call(c), String(new MessageEvent('m')), \
                   Object.getPrototypeOf(MessagePort.prototype) === EventTarget.prototype, Object.getPrototypeOf(MessageEvent) === Event, c.port1 === c.port1, \
                   Object.keys(MessageEvent.prototype).sort().join(), Object.keys(MessageChannel.prototype).join(), postMessage.length, \
                   Object.prototype.propertyIsEnumerable.call(window, 'postMessage'), MessageEvent.length, MessageChannel.length, c.port1.onmessage, c.port1.onmessageerror)"),
            "close,onmessage,onmessageerror,postMessage,start|[object MessagePort]|[object MessageChannel]|[object MessageEvent]|true|true|true|\
             data,initMessageEvent,lastEventId,origin,ports,source|port1,port2|1|true|1|0||"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    #[test]
    fn window_messages_and_message_events() {
        let mut h = host();
        h.lend_document(
            browser_dom::parse_html(b"<!DOCTYPE html><body onmessageerror=\"L.push('attr:' + event.type)\"><div id=d></div></body>"),
            false,
            Default::default(),
        );
        let mut s = |src: &str| message_step(&mut h, src);
        s("var L = []; function t(f) { try { f(); return 'ok' } catch (e) { return e.name } }");
        // Every form that reaches this window, in order, as tasks.
        assert_eq!(
            s("function seen(e) { L.push([e.data, e.origin, e.source === window, e.ports.length, e.isTrusted, e.target === window, e.lastEventId === '', e.type].join()) } \
               addEventListener('message', seen); \
               postMessage('a'); postMessage('b', '/'); postMessage('c', '*'); postMessage('d', 'https://example.test'); postMessage('e', 'HTTPS://EXAMPLE.TEST/x/y'); \
               postMessage('f', {targetOrigin: 'https://example.test/'}); postMessage('g', {}); postMessage('h', '*', undefined); postMessage('no', 'https://example.org'); \
               postMessage('no2', {targetOrigin: 'http://example.test'}); postMessage('i', null); postMessage('j', {unknown: 1}); postMessage('k', {transfer: undefined}); \
               postMessage('no3', 'https://example.test:8443'); L.push('sync')"),
            "sync|".to_owned()
                + &["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k"].map(|m| format!("{m},https://example.test,true,0,true,true,true,message")).join("|")
        );
        assert_eq!(
            s("var er = new Error('x'); \
               L.push(t(() => postMessage()), t(() => postMessage('', 'http://foo bar')), t(() => postMessage('', 'example.org')), t(() => postMessage('', '*', null)), \
                   t(() => postMessage('', '*', 1)), t(() => postMessage('', '*', {length: 1})), t(() => postMessage('', {transfer: null})), \
                   t(() => postMessage('', {targetOrigin: 'http://foo bar'})), t(() => postMessage({f() {}}, '*')), t(() => postMessage('x', undefined, undefined)), \
                   t(() => postMessage('', 'InvalidOrigin')), t(() => postMessage.call(document, 'x'))); \
               try { postMessage({get a() { throw er }}, '*') } catch (e) { L.push(e === er) }"),
            "TypeError|SyntaxError|SyntaxError|TypeError|TypeError|TypeError|TypeError|SyntaxError|DataCloneError|SyntaxError|SyntaxError|TypeError|true"
        );
        // The clone keeps the value's shape; ports arrive in `ports`.
        assert_eq!(
            s("removeEventListener('message', seen); var o = {}; o.self = o; \
               onmessage = function (e) { L.push(e.data[0] === e.data[1], e.data[0].self === e.data[0], e.data[0] !== o, this === window) }; postMessage([o, o], '*')"),
            "true|true|true|true"
        );
        assert_eq!(
            s("var c = new MessageChannel(); \
               onmessage = function (e) { L.push(e.ports.length, e.data[0] === e.ports[0], e.ports[1] instanceof MessagePort, Object.isFrozen(e.ports), t(() => e.ports.push(1))) }; \
               postMessage([c.port1], '*', [c.port1, c.port2])"),
            "2|true|true|true|TypeError"
        );
        // `body` forwards the two handlers to `window`; no other node has them.
        assert_eq!(
            s("onmessage = null; var d = document.getElementById('d'), f = function () {}; document.body.onmessage = f; \
               L.push(window.onmessage === f, document.body.onmessage === f, t(() => Object.getOwnPropertyDescriptor(HTMLBodyElement.prototype, 'onmessage').get.call(d)), \
                   'onmessage' in d, 'onmessage' in document, 'onmessage' in window, 'onmessageerror' in document.body, typeof window.onmessageerror, \
                   'onmessage' in document.createElement('frameset')); \
               window.onmessage = null; dispatchEvent(new MessageEvent('messageerror'))"),
            "true|true|TypeError|false|false|true|true|function|true|attr:messageerror"
        );
        // `MessageEvent` from script.
        assert_eq!(
            s("var c = new MessageChannel(), e = new MessageEvent('x', {data: 5, origin: 'o', lastEventId: 'i', source: c.port1, ports: [c.port2], bubbles: true}); \
               L.push(e.type, e.data, e.origin, e.lastEventId, e.source === c.port1, e.ports[0] === c.port2, Object.isFrozen(e.ports), e.bubbles, e.isTrusted); \
               var d = new MessageEvent('y'); L.push(d.data, d.origin === '' && d.lastEventId === '', d.source, d.ports.length, d.ports === d.ports)"),
            "x|5|o|i|true|true|true|true|false||true||0|true"
        );
        assert_eq!(
            s("L.push(t(() => new MessageEvent()), t(() => new MessageEvent('x', {source: {}})), t(() => new MessageEvent('x', {ports: [1]})), \
                   t(() => new MessageEvent('x', {ports: null})), t(() => d.initMessageEvent()), t(() => MessageEvent('x')), t(() => new MessageEvent('x', 5)), \
                   new MessageEvent('x', {source: window}).source === window, new MessageEvent('x', {data: undefined}).data, \
                   t(() => MessageEvent.prototype.initMessageEvent.call(new Event('x'), 'y')), t(() => Object.getOwnPropertyDescriptor(MessageEvent.prototype, 'data').get.call(new Event('x'))), \
                   'initMessageEvent' in d, 'webkitInitMessageEvent' in d)"),
            "TypeError|TypeError|TypeError|TypeError|TypeError|TypeError|TypeError|true||TypeError|TypeError|true|false"
        );
        assert_eq!(
            s("d.initMessageEvent('z', true, true, 7, 'org', 'id', window, [c.port1]); \
               L.push(d.type, d.bubbles, d.cancelable, d.data, d.origin, d.lastEventId, d.source === window, d.ports[0] === c.port1, Object.isFrozen(d.ports)); \
               d.initMessageEvent('w'); L.push(d.type, d.bubbles, d.data, d.origin === '', d.source, d.ports.length); \
               class Sub extends MessageEvent {} var sub = new Sub('s', {data: 1}); L.push(sub instanceof Sub, sub.data)"),
            "z|true|true|7|org|id|true|true|true|w|false||true||0|true|1"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// The window surface of roadmap 19q: `DOMException`, the `error`
    /// and rejection events, idle callbacks, the window's members and
    /// interface objects, the SVG interfaces and the small event classes.
    #[test]
    fn the_window_reports_errors_and_has_its_interfaces() {
        let mut h = host();
        h.lend_document(
            browser_dom::parse_html(b"<!DOCTYPE html><body><div id=d></div><svg id=s class=k><g><circle id=c /></g></svg><math id=m></math><input id=i><a id=a href=#>x</a></body>"),
            false,
            Default::default(),
        );
        let mut s = |src: &str| message_step(&mut h, src);
        s("var L = []; function t(f) { try { f(); return 'ok' } catch (e) { return e.name } }");
        // DOMException: a class, and what the platform throws.
        assert_eq!(
            s("var x = new DOMException('m', 'NotFoundError'), y = new DOMException(), z; try { document.body.removeChild(document.createElement('p')) } catch (e) { z = e } \
               L.push(x.name, x.message, x.code, x instanceof Error, x instanceof DOMException, String(x), Object.prototype.toString.call(x), y.name, y.message === '', y.code, \
                   DOMException.NOT_FOUND_ERR, x.DATA_CLONE_ERR, z instanceof DOMException, z.name, z.code, typeof z.stack, t(() => DOMException('m')), \
                   t(() => structuredClone(() => 1)), Object.keys(DOMException.prototype).slice(0, 3).join(), new DOMException('q', 'AbortError').code)"),
            "NotFoundError|m|8|true|true|NotFoundError: m|[object DOMException]|Error|true|0|8|25|true|NotFoundError|8|string|TypeError|DataCloneError|name,message,code|20"
        );
        // An uncaught error is an `error` event at `window`; `onerror`
        // takes its parts and handles it by returning true.
        assert_eq!(
            s("addEventListener('error', function seen(e) { L.push([e instanceof ErrorEvent, e.type, e.cancelable, e.message, e.error && e.error.message, typeof e.filename, typeof e.lineno, e.isTrusted, window.event === e].join()) }); \
               setTimeout(() => { throw new Error('boom') }, 0)"),
            "true,error,true,Uncaught Error: boom,boom,string,number,true,true"
        );
        assert_eq!(lines(&mut h).len(), 1, "not handled: logged");
        let mut s = |src: &str| message_step(&mut h, src);
        assert_eq!(
            s("onerror = function (message, file, line, column, error) { L.push('onerror', arguments.length, message, error.message, typeof line); return true }; \
               setTimeout(() => { throw new TypeError('two') }, 0); document.getElementById('d').addEventListener('click', () => { throw new RangeError('three') }); \
               document.getElementById('d').click(); reportError(new Error('four')); L.push(t(() => reportError()))"),
            "true,error,true,Uncaught RangeError: three,three,string,number,true,true|onerror|5|Uncaught RangeError: three|three|number|\
             true,error,true,Uncaught Error: four,four,string,number,true,true|onerror|5|Uncaught Error: four|four|number|TypeError|\
             true,error,true,Uncaught TypeError: two,two,string,number,true,true|onerror|5|Uncaught TypeError: two|two|number"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new(), "handled: not logged");
        let mut s = |src: &str| message_step(&mut h, src);
        // Rejections nobody handles, and one handled late.
        assert_eq!(
            s("onerror = null; var p; onunhandledrejection = function (e) { L.push([e instanceof PromiseRejectionEvent, e.type, e.cancelable, e.reason, e.promise === p].join()); e.preventDefault() }; \
               addEventListener('rejectionhandled', e => L.push('handled:' + e.reason + ':' + (e.promise === p) + ':' + e.cancelable)); \
               p = Promise.reject('why'); Promise.reject('caught').catch(() => {}); setTimeout(() => p.catch(() => {}), 0)"),
            "true,unhandledrejection,true,why,true|handled:why:true:false"
        );
        assert_eq!(
            s("onunhandledrejection = null; var q = Promise.resolve(); \
               L.push(t(() => new PromiseRejectionEvent('x')), t(() => new PromiseRejectionEvent('x', {})), new PromiseRejectionEvent('x', {promise: q, reason: 1}).reason, \
                   new ErrorEvent('e', {message: 'm', lineno: 3, colno: 4, filename: 'f', error: q}).lineno, new ErrorEvent('e').error, new ErrorEvent('e').message === '', \
                   'onrejectionhandled' in window, 'onunhandledrejection' in document.body, 'onunhandledrejection' in document.getElementById('d'))"),
            "TypeError|TypeError|1|3||true|true|true|false"
        );
        // Idle callbacks: tasks, in order, cancellable.
        assert_eq!(
            s("var a = requestIdleCallback(d => L.push(['idle', d instanceof IdleDeadline, d.didTimeout, d.timeRemaining() > 0 && d.timeRemaining() <= 50].join())); \
               var b = requestIdleCallback(() => L.push('cancelled')); requestIdleCallback(() => L.push('second'), {timeout: 10}); cancelIdleCallback(b); \
               L.push(a > 0 && b > a, t(() => requestIdleCallback()), t(() => requestIdleCallback(1)), t(() => new IdleDeadline()))"),
            "true|TypeError|TypeError|TypeError|idle,true,false,true|second"
        );
        // The window's own members and the interface objects.
        assert_eq!(
            s("name = 5; status = 7; \
               L.push(name === '5', status === '7', origin, isSecureContext, crossOriginIsolated, length, opener, closed, frameElement, window.event, alert('x'), confirm('x'), prompt('x'), \
                   open('https://example.test/'), focus(), blur(), print(), window instanceof Window, navigator instanceof Navigator, location instanceof Location, \
                   screen instanceof Screen, visualViewport instanceof VisualViewport, visualViewport instanceof EventTarget, document instanceof HTMLDocument, \
                   String(window), String(navigator), document.firstChild instanceof DocumentType, document.firstChild instanceof Node, t(() => new Window()), \
                   (origin = 3, origin), (length = 4, length))"),
            "true|true|https://example.test|true|false|0||false||||false||||||true|true|true|true|true|true|true|[object Window]|[object Navigator]|true|true|TypeError|3|4"
        );
        // SVG and MathML elements have their interfaces.
        assert_eq!(
            s("var sv = document.getElementById('s'), c = document.getElementById('c'), m = document.getElementById('m'), d = document.getElementById('d'); \
               L.push(sv instanceof SVGSVGElement, sv instanceof SVGGraphicsElement, sv instanceof SVGElement, sv instanceof Element, sv instanceof HTMLElement, \
                   c instanceof SVGCircleElement, c instanceof SVGGeometryElement, Object.prototype.toString.call(c), c.ownerSVGElement === sv, sv.ownerSVGElement, \
                   sv.className instanceof SVGAnimatedString, sv.className.baseVal, sv.className === sv.className, (sv.className.baseVal = 'z', sv.getAttribute('class')), sv.className.animVal, \
                   typeof d.className, m instanceof MathMLElement, d instanceof SVGElement, document.createElementNS('http://www.w3.org/2000/svg', 'path') instanceof SVGPathElement, \
                   t(() => Object.getOwnPropertyDescriptor(SVGElement.prototype, 'className').get.call(d)), typeof sv.style, t(() => new SVGElement()))"),
            "true|true|true|true|false|true|true|[object SVGCircleElement]|true||true|k|true|z|z|string|true|false|true|TypeError|object|TypeError"
        );
        // The small event classes.
        assert_eq!(
            s("var an = new AnimationEvent('animationend', {animationName: 'spin', elapsedTime: 1.5, bubbles: true}), tr = new TransitionEvent('transitionend', {propertyName: 'top'}), \
                   cl = new CloseEvent('close', {code: 65537, reason: 'r', wasClean: 1}); \
               L.push(an.animationName, an.elapsedTime, an.pseudoElement === '', an.bubbles, an instanceof Event, tr.propertyName, tr.elapsedTime, cl.code, cl.reason, cl.wasClean, \
                   new PageTransitionEvent('pageshow', {persisted: true}).persisted, new ToggleEvent('toggle', {newState: 'open'}).newState, new ToggleEvent('toggle').oldState === '', \
                   t(() => new AnimationEvent()), t(() => AnimationEvent('x')), t(() => new AnimationEvent('x', {elapsedTime: NaN})), \
                   t(() => Object.getOwnPropertyDescriptor(AnimationEvent.prototype, 'elapsedTime').get.call(tr)), 'onanimationend' in d, 'ontransitionend' in window, String(an))"),
            "spin|1.5|true|true|true|top|0|1|r|true|true|open|true|TypeError|TypeError|TypeError|TypeError|true|true|[object AnimationEvent]"
        );
        // A DOMException is cloned; focus moves at once with its events.
        assert_eq!(
            s("var e2 = structuredClone(new DOMException('m', 'AbortError')), i = document.getElementById('i'), a = document.getElementById('a'), F = []; \
               ['focus', 'blur', 'focusin', 'focusout'].forEach(k => document.addEventListener(k, e => F.push(k + ':' + e.target.id + ':' + (e.relatedTarget && e.relatedTarget.id) + ':' + \
                   (document.activeElement.id || document.activeElement.localName)), true)); \
               L.push(e2 instanceof DOMException, e2.name, e2.message, e2.code, document.activeElement === document.body, document.hasFocus()); \
               i.focus(); L.push(document.activeElement === i, i.matches(':focus')); a.focus(); d.focus(); L.push(document.activeElement === a); a.blur(); \
               L.push(document.activeElement === document.body, F.join(' '))"),
            "true|AbortError|m|20|true|true|true|true|true|true|\
             focus:i:null:i focusin:i:null:i blur:i:a:body focusout:i:a:body focus:a:i:a focusin:a:i:a blur:a:null:body focusout:a:null:body"
        );
        // The doctype's members, `navigator` and `screen` on their
        // prototypes, and what SVG elements share with HTML ones.
        assert_eq!(
            s("var dt = document.firstChild, ua = Object.getOwnPropertyDescriptor(Navigator.prototype, 'userAgent').get; \
               L.push(dt.name, dt.publicId === '', dt.systemId === '', typeof dt.remove, Object.keys(Navigator.prototype).includes('userAgent'), Object.getOwnPropertyNames(navigator).length, \
                   navigator.userAgent === ua.call(navigator), t(() => ua.call({})), typeof screen.width, Object.getOwnPropertyNames(screen).length, sv.tabIndex, \
                   (sv.tabIndex = 2, sv.getAttribute('tabindex')), sv.autofocus, typeof sv.focus, c.viewportElement === sv, m.tabIndex, (sv.focus(), document.activeElement === sv))"),
            "html|true|true|function|true|0|true|TypeError|number|0|-1|2|false|function|true|-1|true"
        );
        // Data transfers and the events that carry them.
        assert_eq!(
            s("var T = new DataTransfer(), f = new File(['x'], 'n.txt', {type: 'text/plain'}); T.setData('text', 'hi'); T.setData('URL', '#c\\r\\nhttps://a.test/\\r\\nhttps://b.test/'); T.items.add(f); \
               L.push(T.types.join(), T.getData('text/plain'), T.getData('url'), T.files.length, T.files[0] === f, T.items.length, T.items[0].kind, T.items[2].getAsFile() === f, \
                   t(() => T.items.add('z', 'text/plain')), T.types === T.types, (T.clearData('text'), T.types.join()), new ClipboardEvent('copy', {clipboardData: T}).clipboardData === T, \
                   new ClipboardEvent('copy').clipboardData, new DragEvent('drop', {dataTransfer: T, clientX: 4}).clientX, new DragEvent('drop') instanceof MouseEvent, \
                   t(() => new BeforeUnloadEvent()), t(() => new ClipboardEvent('x', {clipboardData: {}})), String(T), typeof TouchEvent)"),
            "text/plain,text/uri-list,Files|hi|https://a.test/|1|true|3|string|true|NotSupportedError|true|text/uri-list,Files|true||4|true|TypeError|TypeError|[object DataTransfer]|undefined"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    #[test]
    fn sorting_follows_the_steps_and_survives_any_comparator() {
        let mut h = host();
        let mut e = |s: &str| h.eval_to_string(s).unwrap_or_else(|e| format!("threw {e}"));
        // Comparators that are not an order, and strings that change:
        // some permutation comes back, and nothing is lost.
        e("function fill(a) { for (var i = 0; i < 2000; i++) a[i] = (i * 7919) % 1000; return a; }\
           function sum(a) { var s = 0; for (var i = 0; i < a.length; i++) s += Number(a[i]); return s; }\
           var want = sum(fill([])); var n = 0; var odd = () => (n++ % 3) - 1;");
        assert_eq!(e("var a = fill([]); a.sort(odd) === a && sum(a) === want"), "true");
        assert_eq!(e("sum(fill([]).toSorted(odd)) === want"), "true");
        assert_eq!(e("var t = fill(new Float64Array(2000)); t.sort(odd) === t && sum(t) === want"), "true");
        assert_eq!(e("sum(fill(new Float64Array(2000)).toSorted(odd)) === want"), "true");
        assert_eq!(e("sum(fill([]).sort((x, y) => x > y)) === want && sum(fill([]).sort(() => Math.random() - 0.5)) === want"), "true");
        assert_eq!(e("var k = 0; var o = []; for (var i = 0; i < 2000; i++) o.push({ toString() { return String((k++ * 7919) % 13); } }); o.sort().length"), "2000");

        // The default order: strings by code unit, `undefined` then the
        // holes last.
        assert_eq!(e("var a = [10, 9, 1, 'b', undefined, 'a', , null, true]; a.sort(); [a.map(String).join(), a.length, 7 in a, 8 in a].join('|')"), "\"1,10,9,a,b,null,true,undefined,|9|true|false\"");
        assert_eq!(e("['\\uFF61', '\\uD83D\\uDE00', '\\u00E9', '\\u0100', 'e', ''].sort().map(s => s.charCodeAt(0)).join()"), "\"NaN,101,233,256,55357,65377\"");
        assert_eq!(e("[Symbol()].sort().length + '|' + (() => { try { [Symbol(), 1].sort(); return 'no'; } catch (x) { return x.name; } })()"), "\"1|TypeError\"");
        // With a comparator: numbers, a stable order, NaN as zero.
        assert_eq!(e("[5, 1, 10, 2].sort((x, y) => x - y).join() + '|' + [5, 1, 10, 2].sort((x, y) => y - x).join()"), "\"1,2,5,10|10,5,2,1\"");
        assert_eq!(e("var s = []; for (var i = 0; i < 500; i++) s.push({ k: i % 5, i }); s.sort((x, y) => x.k - y.k); s.every((v, j) => j === 0 || s[j - 1].k < v.k || (s[j - 1].k === v.k && s[j - 1].i < v.i))"), "true");
        assert_eq!(e("[3, 1, 2].sort(() => NaN).join() + '|' + [3, 1, 2].sort(() => ({ valueOf() { return -1; } })).join()"), "\"3,1,2|3,1,2\"");
        assert_eq!(e("var calls = []; [undefined, 2, undefined, 1].sort((x, y) => { calls.push(x, y); return x - y; }).join() + '|' + calls.includes(undefined)"), "\"1,2,,|false\"");
        // A throw stops the sort and leaves the array as it was.
        assert_eq!(e("var a = [3, 2, 1]; var got; try { a.sort(() => { throw new RangeError('stop'); }); } catch (x) { got = x.name; } got + '|' + a.join()"), "\"RangeError|3,2,1\"");
        assert_eq!(e("[null, 1, {}, 'f'].map(c => { try { [].sort(c); return 'ok'; } catch (x) { return x.name; } }).join() + '|' + [2, 1].sort(undefined).join()"), "\"TypeError,TypeError,TypeError,TypeError|1,2\"");
        // Generic, and the methods look like the built-ins they replace.
        assert_eq!(e("var like = { 0: 'b', 1: 'a', 3: 'c', length: 4 }; Array.prototype.sort.call(like) === like && JSON.stringify(like)"), "\"{\\\"0\\\":\\\"a\\\",\\\"1\\\":\\\"b\\\",\\\"2\\\":\\\"c\\\",\\\"length\\\":4}\"");
        assert_eq!(
            e("[Array.prototype.sort, Array.prototype.toSorted, Int8Array.prototype.sort, Int8Array.prototype.toSorted].map(f => f.name + f.length + ('prototype' in f)).join() + '|' + Object.keys(Array.prototype).length + '|' + (Int8Array.prototype.sort === Float64Array.prototype.sort)"),
            "\"sort1false,toSorted1false,sort1false,toSorted1false|0|true\""
        );

        // toSorted: a new array, the holes read as undefined.
        assert_eq!(e("var a = [3, , 1]; var r = a.toSorted(); [r !== a, r.join(), 2 in r, a.join(), 1 in a, Array.isArray(Array.prototype.toSorted.call({ length: 1, 0: 'x' }))].join('|')"), "\"true|1,3,|true|3,,1|false|true\"");
        assert_eq!(e("try { Array.prototype.toSorted.call({ length: 2 ** 32 }); 'no' } catch (x) { x.name }"), "\"RangeError\"");

        // Typed arrays: numbers in order, -0 before +0, NaN last.
        assert_eq!(e("var f = new Float64Array([3, NaN, 0, -0, -1, Infinity]); f.sort(); Array.from(f).join() + '|' + Object.is(f[1], -0) + Object.is(f[2], 0)"), "\"-1,0,0,3,Infinity,NaN|truetrue\"");
        assert_eq!(e("Array.from(new BigInt64Array([3n, -5n, 0n]).sort()).join() + '|' + Array.from(new Uint8Array([3, 200, 7]).sort((x, y) => y - x)).join()"), "\"-5,0,3|200,7,3\"");
        assert_eq!(
            e("var u = new Uint16Array([3, 1, 2]); u.constructor = Array; var r = u.toSorted(); [r !== u, r instanceof Uint16Array, Array.from(r).join(), Array.from(u).join(), new Float32Array([2, 1]).toSorted((x, y) => x - y) instanceof Float32Array].join('|')"),
            "\"true|true|1,2,3|3,1,2|true\""
        );
        assert_eq!(e("[[], {}, null].map(v => { try { Int8Array.prototype.sort.call(v); return 'no'; } catch (x) { return x.name; } }).join() + '|' + (() => { try { new Int8Array(1).toSorted(1); return 'no'; } catch (x) { return x.name; } })()"), "\"TypeError,TypeError,TypeError|TypeError\"");
    }

    #[test]
    fn dynamic_imports_wait_for_their_modules() {
        use browser_ipc_types::ReferrerPolicy as P;
        let mut h = host();
        let page = url("https://example.test/app/page");
        let at = |s: &str| url(&format!("https://example.test/app/{s}"));
        let wanted = |h: &mut ScriptHost| -> Vec<String> {
            let mut v: Vec<String> = h.take_module_requests().into_iter().map(|m| m.url.path().trim_start_matches("/app/").to_owned()).collect();
            v.sort();
            v
        };
        let answer = |h: &mut ScriptHost, name: &str, source: Result<&str, &str>| {
            h.module_fetched(at(name), source.map(str::to_owned).map_err(str::to_owned));
            h.poll_imports();
        };

        // Pending while the module and then its import are fetched.
        h.run_inline_script(
            "var seen = []; function again() { return import('./x.js'); }\
             var p1 = again(); var p2 = import('./x.js');\
             p1.then(m => { seen.push(m); console.log('x', m.x, m.default); }, e => console.log('x failed', String(e)));\
             p2.then(m => { seen.push(m); });",
            &page,
            P::Origin,
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
        assert_eq!(wanted(&mut h), ["x.js"]);
        assert!(h.has_waiting_imports());
        answer(&mut h, "x.js", Ok("import { y } from './y.js'; console.log('x runs'); export const x = y + 1; export default 'dx';"));
        assert_eq!(lines(&mut h), Vec::<String>::new());
        assert_eq!(wanted(&mut h), ["y.js"]);
        // A timer in between leaves it waiting.
        h.run_script("setTimeout(() => console.log('timer'), 0)");
        std::thread::sleep(Duration::from_millis(5));
        h.run_timers(Instant::now());
        assert_eq!(lines(&mut h), ["timer"]);
        answer(&mut h, "y.js", Ok("console.log('y runs'); export const y = 41;"));
        assert_eq!(lines(&mut h), ["y runs", "x runs", "x 42 dx"]);
        assert!(!h.has_waiting_imports());
        assert_eq!(wanted(&mut h), Vec::<String>::new());
        // One module, one namespace, for those that waited and after.
        h.run_script("again().then(m => seen.push(m)); import('https://example.test/app/x.js').then(m => seen.push(m));");
        assert_eq!(h.eval_to_string("seen.length + '|' + seen.every(m => m === seen[0])").as_deref(), Ok("\"4|true\""));
        // The module ran once.
        assert_eq!(lines(&mut h), Vec::<String>::new());

        // Once loaded, an import from a call site that waited before
        // settles one microtask later than one from a site that did not
        // (it keeps its stand-in; browsers settle both alike: the SKIP
        // recorded in the roadmap).
        h.run_inline_script(
            "var order = []; var p = Promise.resolve(); for (var i = 0; i < 8; i++) { p = p.then(() => order.push('t')); }\
             again().then(() => order.push('old')); import('./x.js').then(() => order.push('new'));",
            &page,
            P::Empty,
        );
        let order = h.eval_to_string("order.join('')").expect("order");
        let (new, old) = (order.find("new").expect("new"), order.find("old").expect("old"));
        assert_eq!(order[new + 3..old].len(), 1, "{order}");

        // A fetch that failed: a TypeError, a new one each time.
        h.run_inline_script(
            "var errs = []; function gone() { return import('./gone.js'); }\
             gone().catch(e => { errs.push(e); console.log(e.name, e.message); }); gone().catch(e => errs.push(e));",
            &page,
            P::Empty,
        );
        assert_eq!(wanted(&mut h), ["gone.js"]);
        answer(&mut h, "gone.js", Err("Failed to load module script: HTTP 404"));
        assert_eq!(lines(&mut h), ["TypeError Failed to load module script: HTTP 404"]);
        h.run_script("gone().catch(e => errs.push(e));");
        assert_eq!(h.eval_to_string("errs.length + '|' + errs.every(e => e instanceof TypeError) + '|' + (errs[0] === errs[2])").as_deref(), Ok("\"3|true|false\""));
        assert_eq!(wanted(&mut h), Vec::<String>::new());

        // A module that does not parse: its SyntaxError, the same one.
        h.run_inline_script("var bad = []; var broken = () => import('./broken.js'); broken().catch(e => bad.push(e));", &page, P::Empty);
        let _ = wanted(&mut h);
        answer(&mut h, "broken.js", Ok("export {"));
        h.run_script("broken().catch(e => bad.push(e));");
        assert_eq!(h.eval_to_string("bad.length + '|' + (bad[0] instanceof SyntaxError) + '|' + (bad[0] === bad[1])").as_deref(), Ok("\"2|true|true\""));

        // A module whose import fails or does not parse.
        h.run_inline_script(
            "import('./needs-gone.js').catch(e => console.log('1', e.name, e.message));\
             import('./needs-broken.js').catch(e => console.log('2', e.name, e === bad[0]));",
            &page,
            P::Empty,
        );
        assert_eq!(wanted(&mut h), ["needs-broken.js", "needs-gone.js"]);
        answer(&mut h, "needs-gone.js", Ok("import './gone.js'; console.log('never');"));
        answer(&mut h, "needs-broken.js", Ok("import './broken.js'; console.log('never');"));
        assert_eq!(lines(&mut h), ["1 TypeError Failed to load module script: HTTP 404", "2 SyntaxError true"]);

        // A module that throws: the thrown value, each time; one that
        // does not link: a SyntaxError.
        h.run_inline_script(
            "var thrown = []; var t = () => import('./throws.js'); t().catch(e => thrown.push(e));\
             import('./nolink.js').catch(e => console.log('nolink', e.name));",
            &page,
            P::Empty,
        );
        let _ = wanted(&mut h);
        answer(&mut h, "throws.js", Ok("console.log('throwing'); throw { boom: 1 };"));
        answer(&mut h, "nolink.js", Ok("import { nothing } from './y.js';"));
        h.run_script("t().catch(e => thrown.push(e));");
        assert_eq!(lines(&mut h), ["throwing", "nolink SyntaxError"]);
        assert_eq!(h.eval_to_string("thrown.length + '|' + (thrown[0] === thrown[1]) + '|' + thrown[0].boom").as_deref(), Ok("\"2|true|1\""));

        // A namespace with a `then` export is a thenable, as for any
        // import; a specifier that does not resolve rejects at once.
        h.run_inline_script(
            "import('./thenable.js').then(v => console.log('got', v));\
             import('lodash').catch(e => console.log(e.name, e.message.slice(0, 43)));",
            &page,
            P::Empty,
        );
        assert_eq!(lines(&mut h), ["TypeError Failed to resolve module specifier \"lodash\""]);
        answer(&mut h, "thenable.js", Ok("export function then(resolve) { resolve('from then'); }"));
        assert_eq!(lines(&mut h), ["got from then"]);

        // A rejection nobody handles is reported once; a handled one is
        // not.
        h.run_inline_script("import('./gone.js'); import('./late-gone.js');", &page, P::Empty);
        let l = lines(&mut h);
        assert!(l.len() == 1 && l[0].contains("Uncaught (in promise)") && l[0].contains("HTTP 404"), "{l:?}");
        answer(&mut h, "late-gone.js", Err("Failed to load module script: HTTP 500"));
        let l = lines(&mut h);
        assert!(l.len() == 1 && l[0].contains("Uncaught (in promise)") && l[0].contains("HTTP 500"), "{l:?}");

        // A module script waits at its top level for its own import,
        // with the module's URL as the import's base and referrer.
        let main = url("https://cdn.test/lib/main.js");
        let _ = wanted(&mut h);
        let mut root = h.parse_module("const m = await import('./part.js'); console.log('main has', m.part);", &main, true, P::SameOrigin).expect("parses");
        assert_eq!(h.poll_module(&mut root), ModuleProgress::Ready);
        h.run_module(root);
        let part = url("https://cdn.test/lib/part.js");
        assert_eq!(h.take_module_requests(), vec![ModuleFetch { url: part.clone(), referrer: Some(main), policy: P::SameOrigin }]);
        h.module_fetched(part, Ok("export const part = 7;".to_owned()));
        h.poll_imports();
        assert_eq!(lines(&mut h), ["main has 7"]);

        // A module in the map whose graph is there too is imported
        // without waiting, though nothing loaded its graph before.
        h.module_fetched(at("dep.js"), Ok("export const dep = 1;".to_owned()));
        h.module_fetched(at("top.js"), Ok("import { dep } from './dep.js'; export const top = dep + 1;".to_owned()));
        h.run_inline_script("import('./top.js').then(m => console.log('top', m.top));", &page, P::Empty);
        assert_eq!(lines(&mut h), ["top 2"]);
        assert!(!h.has_waiting_imports());
    }

    #[test]
    fn element_style_edits_the_style_attribute_and_computed_style_is_read_only() {
        let mut h = host();
        let doc = browser_dom::parse_html(
            b"<!DOCTYPE html><html><body><div id=d style='color: RED; margin: 1px 2px; --x: 7; width: var(--w)'>t</div><p id=p></p></body></html>",
        );
        h.lend_document(doc, false, Default::default());
        let s = |h: &mut ScriptHost, src: &str| h.eval_to_string(src).map_err(|e| e.to_string());

        // Reads: camelCase, dashed, shorthands rebuilt, custom properties,
        // `var()` as written, indices and length.
        assert_eq!(
            s(&mut h, "var d = document.getElementById('d'), st = d.style; \
                       [st instanceof CSSStyleDeclaration, st === d.style, st.color, st.getPropertyValue('COLOR'), st['margin-top'], st.marginRight, st.margin, st.getPropertyValue('--x'), st.width, st.marginTop, \
                        st.length, st.item(0), st[1], JSON.stringify(st.item(99)), st.cssText, String(st.parentRule), 'color' in st, 'backgroundColor' in st, 'cssFloat' in st, 'columnCount' in st, 0 in st, 7 in st, Object.keys(st).join(), [...st].length].join('|')").as_deref(),
            Ok("\"true|true|red|red|1px|2px|1px 2px|7|var(--w)|1px|7|color|margin-top|\\\"\\\"|color: red; margin: 1px 2px; --x: 7; width: var(--w);|null|true|true|true|false|true|false|0,1,2,3,4,5,6|7\"")
        );
        assert!(!h.take_dom_mutated(), "reading changes nothing");
        // Writes: normalized values, priorities, cssFloat, an unknown
        // property, an invalid value.
        assert_eq!(
            s(&mut h, "st.backgroundColor = '#ff0000'; st.setProperty('padding-left', '3px', 'important'); st.cssFloat = 'left'; st.display = 'TABLE'; st.nope = 'x'; st.color = 'notacolor'; st.setProperty('color', 'blue', 'bogus'); st.setProperty('column-count', '2'); \
                       [d.getAttribute('style'), st.getPropertyPriority('padding-left'), st.getPropertyPriority('color'), st.float, st.display, st.color, st.nope, st.length].join('|')").as_deref(),
            Ok("\"color: red; margin: 1px 2px; --x: 7; width: var(--w); background-color: rgb(255, 0, 0); padding-left: 3px !important; float: left; display: table;|important||left|table|red|x|11\"")
        );
        assert!(h.take_dom_mutated(), "a write restyles");
        // An unchanged write changes nothing; a removal gives the old value.
        assert_eq!(s(&mut h, "st.display = 'table'; st.setProperty('padding-left', '3px', 'IMPORTANT'); st.length").as_deref(), Ok("11"));
        assert!(!h.take_dom_mutated());
        assert_eq!(
            s(&mut h, "[st.removeProperty('margin'), JSON.stringify(st.removeProperty('nothing')), st.length, st.margin, st.marginTop, d.getAttribute('style')].join('|')").as_deref(),
            Ok("\"1px 2px|\\\"\\\"|7|||color: red; --x: 7; width: var(--w); background-color: rgb(255, 0, 0); padding-left: 3px !important; float: left; display: table;\"")
        );
        assert!(h.take_dom_mutated());
        // cssText replaces the block (invalid parts dropped, a repeated
        // property kept once, a shorthand collapsed); the attribute follows.
        assert_eq!(
            s(&mut h, "st.cssText = 'color: blue; color: green; zzz: 1; border: 1px solid; width: calc(100% - 10px)'; \
                       [st.length, st.cssText, d.getAttribute('style') === st.cssText, st.borderTopStyle, st.border, st.borderColor, st.width].join('|')").as_deref(),
            Ok("\"14|color: green; border: 1px solid; width: calc(100% - 10px);|true|solid|1px solid|currentcolor|calc(100% - 10px)\"")
        );
        // `setAttribute` is seen at once; `!important` through it; an
        // empty or null value removes; custom properties are trimmed.
        assert_eq!(
            s(&mut h, "d.setAttribute('style', 'opacity: .5; color: red !important'); var a = [st.opacity, st.length, st.getPropertyPriority('color'), st.cssText]; \
                       st.color = ''; st.setProperty('--my-var', '  12px '); st.opacity = null; \
                       a.push(st.length, st.getPropertyValue('--my-var'), d.getAttribute('style')); a.join('|')").as_deref(),
            Ok("\"0.5|2|important|opacity: 0.5; color: red !important;|1|12px|--my-var: 12px;\"")
        );
        // A `var()` under a shorthand name reads back there, not on the
        // longhands; a longhand set afterwards replaces it.
        assert_eq!(
            s(&mut h, "st.margin = 'var(--m)'; var a = [st.margin, JSON.stringify(st.marginTop), st.cssText]; st.marginTop = '1px'; a.push(st.cssText); a.join('|')").as_deref(),
            Ok("\"var(--m)|\\\"\\\"|--my-var: 12px; margin: var(--m);|--my-var: 12px; margin-top: 1px;\"")
        );
        // Errors: wrong receivers, a text node has no style.
        assert_eq!(
            s(&mut h, "var errs = []; var tryit = f => { try { f(); errs.push('ok') } catch (e) { errs.push(e.name) } }; \
                       tryit(() => Object.getOwnPropertyDescriptor(CSSStyleDeclaration.prototype, 'color').get.call({})); \
                       tryit(() => CSSStyleDeclaration.prototype.getPropertyValue.call(1, 'color')); \
                       tryit(() => Object.getOwnPropertyDescriptor(Element.prototype, 'style').get.call(d.firstChild)); tryit(() => new CSSStyleDeclaration()); \
                       tryit(() => getComputedStyle({})); tryit(() => getComputedStyle(document)); tryit(() => getComputedStyle(d.firstChild)); errs.join(',')").as_deref(),
            Ok("\"TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError\"")
        );
        // A method called on the proxy itself finds its declarations.
        assert_eq!(s(&mut h, "CSSStyleDeclaration.prototype.getPropertyValue.call(st, 'margin-top')").as_deref(), Ok("\"1px\""));
        // `grid-gap` is `gap`; `revert` reads back as written; layer lists.
        assert_eq!(
            s(&mut h, "st.cssText = ''; st.gridGap = '1px'; st.color = 'revert'; st.backgroundImage = 'url(a.png), none'; st.textDecoration = 'underline wavy red'; \
                       [st.gap, st.gridGap, st.cssText, st.backgroundImage, st.textDecoration].join('|')").as_deref(),
            Ok("\"1px|1px|gap: 1px; color: revert; background-image: url(\\\"a.png\\\"), none; text-decoration: underline wavy red;|url(\\\"a.png\\\"), none|underline wavy red\"")
        );
        // `word-wrap` is `overflow-wrap`, both ways; the text properties
        // of roadmap item 4a block 1 read back as written.
        assert_eq!(
            s(&mut h, "st.cssText = ''; st.wordWrap = 'break-word'; var a = [st.overflowWrap, st.wordWrap, st['word-wrap'], st.cssText]; \
                       st.overflowWrap = 'anywhere'; st.letterSpacing = '.5em'; st.wordBreak = 'break-all'; st.textOverflow = 'ellipsis'; \
                       a.push(st.wordWrap, st.cssText); st.letterSpacing = '10%'; a.push(st.letterSpacing); a.join('|')").as_deref(),
            Ok("\"break-word|break-word|break-word|overflow-wrap: break-word;|anywhere|overflow-wrap: anywhere; letter-spacing: 0.5em; word-break: break-all; text-overflow: ellipsis;|0.5em\"")
        );
        // `word-spacing` ("Working sites first" 6h): camelCase and dashed,
        // percentages kept, an invalid value ignored.
        assert_eq!(
            s(&mut h, "st.cssText = ''; st.wordSpacing = '.5em'; var a = [st.wordSpacing, st['word-spacing']]; st.wordSpacing = '20%'; a.push(st.wordSpacing); \
                       st.wordSpacing = 'auto'; a.push(st.wordSpacing, st.cssText); a.join('|')").as_deref(),
            Ok("\"0.5em|0.5em|20%|20%|word-spacing: 20%;\"")
        );
        // Computed style without a view lent: empty, and read-only.
        assert_eq!(
            s(&mut h, "var cs = getComputedStyle(d); var errs = []; var tryit = f => { try { f() } catch (e) { errs.push(e.name) } }; \
                       tryit(() => cs.color = 'red'); tryit(() => cs.setProperty('color', 'red')); tryit(() => cs.removeProperty('color')); tryit(() => cs.cssText = ''); \
                       [cs instanceof CSSStyleDeclaration, cs.length, JSON.stringify(cs.color), JSON.stringify(cs.cssText), getComputedStyle(d, '::nope').length, getComputedStyle(d, null) !== cs, errs.join(',')].join('|')").as_deref(),
            Ok("\"true|0|\\\"\\\"|\\\"\\\"|0|true|NoModificationAllowedError,NoModificationAllowedError,NoModificationAllowedError,NoModificationAllowedError\"")
        );
        // A detached element's style works and is not a tree change.
        h.take_dom_mutated();
        assert_eq!(
            s(&mut h, "var e = document.createElement('div'); e.style.color = 'red'; e.style.setProperty('width', '10px', 'important'); [e.style.cssText, e.getAttribute('style')].join('|')").as_deref(),
            Ok("\"color: red; width: 10px !important;|color: red; width: 10px !important;\"")
        );
        assert!(!h.take_dom_mutated(), "a detached element is not on screen");
    }

    #[test]
    fn style_sheets_and_their_rules_are_objects() {
        let mut h = host();
        let doc = browser_dom::parse_html(
            b"<!DOCTYPE html><html><head><style id=s media='screen and (min-width:1px)' title=main>\
            @import url(\"http://example.test/a.css\") print;\n\
            @namespace svg url(http://www.w3.org/2000/svg);\n\
            .a, b > c { color: RED; margin: 1px 2px }\n\
            @media (min-width:100px) { .m { color: blue } @supports (display:grid) { .g { top: 0 } } }\n\
            @font-face { font-family: F; src: url(http://example.test/f.woff2) }\n\
            @keyframes spin { from { opacity: 0 } 50%, to { opacity: 1 } }\n\
            @layer base, top;\n\
            @layer base { .l { left: 0 } }\n\
            @page :first { margin: 1in }\n\
            @property --p { syntax: \"<length>\"; inherits: false; initial-value: 0px }\n\
            @counter-style thumbs { system: cyclic; symbols: \"x\"; suffix: \" \" }\n\
            @container card (min-width: 10px) { .c { right: 0 } }\n\
            @scope (.s) to (.e) { .i { bottom: 0 } }\n\
            @starting-style { .st { opacity: 0 } }\n\
            </style><style id=t type='text/plain'>.x{}</style><link id=l rel=stylesheet href='http://example.test/x.css'>\
            </head><body><div id=d class=a>t</div></body></html>",
        );
        h.lend_document(doc, false, Default::default());
        let mut wrong = Vec::new();
        let mut check = |h: &mut ScriptHost, src: &str, want: &str| {
            let got = match h.eval_to_string(src) {
                Ok(s) => s,
                Err(e) => format!("threw {e}"),
            };
            let got = got.strip_prefix('"').and_then(|g| g.strip_suffix('"')).unwrap_or(&got).replace("\\n", "\n").replace("\\\"", "\"");
            if got != want {
                wrong.push(format!("{src}\n   got: {got}\n  want: {want}"));
            }
        };
        let prelude = "var s = document.getElementById('s'), sh = s.sheet, R = sh.cssRules; var errs = f => { try { return String(f()) } catch (e) { return e.name } };";
        check(&mut h, &format!("{prelude} [document.styleSheets instanceof StyleSheetList, document.styleSheets.length, document.styleSheets[0] === sh, document.styleSheets.item(0) === sh, \
            document.styleSheets === document.styleSheets, sh instanceof CSSStyleSheet, sh instanceof StyleSheet, String(document.getElementById('t').sheet), String(document.getElementById('l').sheet), \
            sh.ownerNode === s, String(sh.href), sh.title, sh.type, sh.media.mediaText, sh.media.length, sh.media[0], sh.media instanceof MediaList, sh.media === sh.media, sh.disabled, \
            String(sh.parentStyleSheet), String(sh.ownerRule), R === sh.cssRules, R === sh.rules, R instanceof CSSRuleList, R.length].join('|')"),
            "true|1|true|true|true|true|true|null|null|true|null|main|text/css|screen and (min-width: 1px)|1|screen and (min-width: 1px)|true|true|false|null|null|true|true|true|14");
        check(&mut h, "[...R].map(r => r.constructor.name).join()",
            "CSSImportRule,CSSNamespaceRule,CSSStyleRule,CSSMediaRule,CSSFontFaceRule,CSSKeyframesRule,CSSLayerStatementRule,CSSLayerBlockRule,CSSPageRule,CSSPropertyRule,CSSCounterStyleRule,CSSContainerRule,CSSScopeRule,CSSStartingStyleRule");
        check(&mut h, "[...R].map(r => r.type).join()", "3,10,1,4,5,7,0,0,6,0,11,0,0,0");
        check(&mut h, "[...R].map(r => r.cssText).join('\\n')",
            "@import url(\"http://example.test/a.css\") print;\n\
             @namespace svg url(\"http://www.w3.org/2000/svg\");\n\
             .a, b > c { color: red; margin: 1px 2px; }\n\
             @media (min-width: 100px) {\n  .m { color: blue; }\n  @supports (display:grid) {\n  .g { top: 0px; }\n}\n}\n\
             @font-face { font-family: F; src: url(\"http://example.test/f.woff2\"); }\n\
             @keyframes spin {\n  0% { opacity: 0; }\n  50%, 100% { opacity: 1; }\n}\n\
             @layer base, top;\n\
             @layer base {\n  .l { left: 0px; }\n}\n\
             @page :first { margin: 1in; }\n\
             @property --p { syntax: \"<length>\"; inherits: false; initial-value: 0px; }\n\
             @counter-style thumbs { system: cyclic; symbols: \"x\"; suffix: \" \"; }\n\
             @container card (min-width: 10px) {\n  .c { right: 0px; }\n}\n\
             @scope (.s) to (.e) {\n  .i { bottom: 0px; }\n}\n\
             @starting-style {\n  .st { opacity: 0; }\n}");
        // Each rule's own members.
        check(&mut h, "var im = R[0], ns = R[1], st = R[2], me = R[3], ff = R[4], kf = R[5], ls = R[6], lb = R[7], pg = R[8], pr = R[9], cs = R[10], co = R[11], sc = R[12], ss = R[13]; \
            [im.href, im.media.mediaText, String(im.layerName), String(im.supportsText), im.parentStyleSheet === sh, String(im.parentRule), ns.namespaceURI, ns.prefix, \
            st.selectorText, st.style.color, st.style.margin, st.style.length, st.style === st.style, st.style.parentRule === st, st.style instanceof CSSStyleDeclaration, st.cssRules.length, st instanceof CSSGroupingRule, \
            me.conditionText, me.media.mediaText, me.cssRules.length, me.cssRules[1].conditionText, me.cssRules[1].parentRule === me, me.cssRules[1].cssRules[0].parentRule.parentRule === me, me.cssRules[1].cssRules[0].parentStyleSheet === sh, \
            me instanceof CSSConditionRule, me instanceof CSSRule].join('|')",
            "http://example.test/a.css|print|null|null|true|null|http://www.w3.org/2000/svg|svg|.a, b > c|red|1px 2px|5|true|true|true|0|true|(min-width: 100px)|(min-width: 100px)|2|(display:grid)|true|true|true|true|true");
        check(&mut h, "[ff.style.fontFamily, ff.style.getPropertyValue('src'), ff.style.length, kf.name, kf.length, kf.cssRules.length, kf[0] === kf.cssRules[0], kf[0].keyText, kf[1].keyText, kf[1].style.opacity, kf[0] instanceof CSSKeyframeRule, kf[0].parentRule === kf, \
            kf.findRule('from') === kf[0], kf.findRule(' 50% ,100%') === kf[1], String(kf.findRule('50%')), ls.nameList.join(), ls.nameList === ls.nameList, Object.isFrozen(ls.nameList), lb.name, lb.cssRules[0].selectorText, \
            pg.selectorText, pg.style.marginTop, pr.name, pr.syntax, pr.inherits, pr.initialValue, cs.name, cs.system, cs.symbols, JSON.stringify(cs.suffix), JSON.stringify(cs.pad), co.containerName, co.containerQuery, co.conditionText, sc.start, sc.end, ss.cssRules.length].join('|')",
            "F|url(\"http://example.test/f.woff2\")|2|spin|2|2|true|0%|50%, 100%|1|true|true|true|true|null|base,top|true|true|base|.l|:first|1in|--p|<length>|false|0px|thumbs|cyclic|\"x\"|\"\\\\\" \\\\\"\"|\"\"|card|(min-width: 10px)|card (min-width: 10px)|.s|.e|1");
        check(&mut h, "[CSSRule.STYLE_RULE, CSSRule.CHARSET_RULE, CSSRule.IMPORT_RULE, CSSRule.MEDIA_RULE, CSSRule.FONT_FACE_RULE, CSSRule.PAGE_RULE, CSSRule.KEYFRAMES_RULE, CSSRule.KEYFRAME_RULE, CSSRule.MARGIN_RULE, CSSRule.NAMESPACE_RULE, \
            CSSRule.COUNTER_STYLE_RULE, CSSRule.SUPPORTS_RULE, CSSRule.FONT_FEATURE_VALUES_RULE, st.STYLE_RULE, kf.KEYFRAMES_RULE, kf[0].type, errs(() => new CSSRule()), errs(() => new CSSStyleRule()), errs(() => CSSStyleSheet()), \
            errs(() => Object.getOwnPropertyDescriptor(CSSRule.prototype, 'cssText').get.call({})), errs(() => Object.getOwnPropertyDescriptor(CSSStyleRule.prototype, 'selectorText').get.call(me)), errs(() => CSSStyleSheet.prototype.insertRule.call({}, 'a{}'))].join()",
            "1,2,3,4,5,6,7,8,9,10,11,12,14,1,7,8,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError");
        // The lists are indexed: no setter, no holes.
        check(&mut h, "[0 in R, 14 in R, '13' in R, String(R[14]), String(R.item(14)), R.item(2) === st, Object.keys(R).length, (R[0] = 1, R[0] === im), delete R[0], delete R[99], errs(() => { 'use strict'; R[0] = 1 }), \
            Object.getOwnPropertyDescriptor(R, 2).value === st, Object.getOwnPropertyDescriptor(R, 2).writable, errs(() => R.item()), Object.prototype.toString.call(R), Object.prototype.toString.call(sh), Object.prototype.toString.call(st), String(sh.media)].join('|')",
            "true|false|true|undefined|null|true|14|true|false|true|TypeError|true|false|TypeError|[object CSSRuleList]|[object CSSStyleSheet]|[object CSSStyleRule]|screen and (min-width: 1px)");
        // insertRule and deleteRule: where a rule may stand, and errors.
        check(&mut h, "[sh.insertRule('.z { color: green }', 2), R.length, R[2].selectorText, R[3] === st, errs(() => sh.insertRule('.q{}', 99)), errs(() => sh.insertRule('}garbage', 2)), errs(() => sh.insertRule('.a{} .b{}', 2)), \
            errs(() => sh.insertRule('@import url(b.css)', 5)), errs(() => sh.insertRule('.q{}', 0)), errs(() => sh.insertRule('@namespace url(x)', 1)), errs(() => sh.insertRule('.q{}', 1)), sh.insertRule('@import url(b.css);', 1), sh.insertRule('@layer zz;'), R[0].cssText, \
            sh.insertRule('.last{}', R.length), errs(() => sh.insertRule()), errs(() => sh.deleteRule(99)), errs(() => sh.deleteRule(3)), R.length].join('|')",
            "2|15|.z|true|IndexSizeError|SyntaxError|SyntaxError|HierarchyRequestError|HierarchyRequestError|InvalidStateError|HierarchyRequestError|1|0|@layer zz;|17|TypeError|IndexSizeError|InvalidStateError|18");
        check(&mut h, "var z = R[4]; sh.deleteRule(4); sh.deleteRule(0); sh.deleteRule(1); sh.deleteRule(R.length - 1); [R.length, String(z.parentStyleSheet), String(z.parentRule), z.cssText, R[2] === st, sh.addRule('.ar', 'top: 1px'), R[R.length - 1].cssText, \
            sh.addRule('.first', 'top: 2px', 2), R[2].selectorText, (sh.removeRule(2), R[2] === st), (sh.removeRule(R.length - 1), R.length)].join('|')",
            "14|null|null|.z { color: green; }|true|-1|.ar { top: 1px; }|-1|.first|true|14");
        check(&mut h, "[me.insertRule('.n { color: red }', 1), me.cssRules.length, me.cssRules[1].selectorText, me.cssRules[1].parentRule === me, errs(() => me.insertRule('@import url(x.css)')), errs(() => me.insertRule('@namespace url(x)')), errs(() => me.insertRule('.q{}', 9)), \
            errs(() => me.insertRule('nope')), (me.deleteRule(0), me.cssRules.length), errs(() => me.deleteRule(5)), me.cssText].join('|')",
            "1|3|.n|true|HierarchyRequestError|HierarchyRequestError|IndexSizeError|SyntaxError|2|IndexSizeError|@media (min-width: 100px) {\n  .n { color: red; }\n  @supports (display:grid) {\n  .g { top: 0px; }\n}\n}");
        // Setters: selectors, declarations, media, keyframes.
        check(&mut h, "st.selectorText = ' div.a ,  p '; var a = [st.selectorText]; st.selectorText = '!!'; a.push(st.selectorText); st.style.color = 'blue'; st.style.setProperty('top', '1px', 'important'); st.style.color = 'nope'; \
            a.push(st.cssText); st.style.cssText = 'left: 2px; zzz: 1'; a.push(st.cssText); st.style = 'right: 3px'; a.push(st.cssText, st.style.removeProperty('right'), st.cssText, st.style.length); st.cssText = '.changed { }'; a.push(st.selectorText); a.join('|')",
            "div.a, p|div.a, p|div.a, p { color: blue; margin: 1px 2px; top: 1px !important; }|div.a, p { left: 2px; }|div.a, p { right: 3px; }|3px|div.a, p { }|0|div.a, p");
        check(&mut h, "me.media.mediaText = 'PRINT, (max-width:5px)'; var a = [me.media.mediaText, me.media.length, me.media[1], me.conditionText]; me.media.appendMedium('screen'); me.media.appendMedium('print'); a.push(me.media.mediaText); \
            me.media.deleteMedium('PRINT'); a.push(me.media.mediaText, errs(() => me.media.deleteMedium('tv')), me.media.item(1), String(me.media.item(5))); me.media = 'all'; a.push(me.media.mediaText, me.cssText.split('\\n')[0]); \
            me.media.mediaText = null; a.push(JSON.stringify(me.media.mediaText), me.media.length); sh.media.appendMedium('print'); a.push(sh.media.mediaText); sh.media = 'screen'; a.push(sh.media.mediaText, sh.media.length); a.join('|')",
            "print, (max-width: 5px)|2|(max-width: 5px)|print, (max-width: 5px)|print, (max-width: 5px), screen|(max-width: 5px), screen|NotFoundError|screen|null|all|@media all {|\"\"|0|screen and (min-width: 1px), print|screen|1");
        check(&mut h, "kf.name = 'turn'; kf.appendRule('25% { opacity: .5 }'); kf.appendRule('nonsense'); var a = [kf.name, kf.length, kf[2].keyText, kf[2].parentRule === kf, kf[2].cssText]; kf[2].keyText = 'to, 10%'; a.push(kf[2].keyText, errs(() => { kf[2].keyText = 'x' }), kf[2].keyText); \
            kf[0].style.opacity = '0.25'; kf.deleteRule('100%,10%'); kf.deleteRule('77%'); a.push(kf.length, kf.cssText); a.join('|')",
            "turn|3|25%|true|25% { opacity: 0.5; }|100%, 10%|SyntaxError|100%, 10%|2|@keyframes turn {\n  0% { opacity: 0.25; }\n  50%, 100% { opacity: 1; }\n}");
        check(&mut h, "ff.style.fontFamily = '\"G H\"'; ff.style.setProperty('font-weight', '700'); ff.style.setProperty('color', 'red'); var a = [ff.cssText, ff.style.length]; ff.style.removeProperty('font-weight'); a.push(ff.style.length); \
            cs.system = 'numeric'; cs.name = 'none'; cs.name = 'hands'; pg.selectorText = ':left'; pg.style.marginTop = '2in'; a.push(cs.cssText, pg.cssText); a.join('|')",
            "@font-face { font-family: \"G H\"; src: url(\"http://example.test/f.woff2\"); font-weight: 700; }|3|2|@counter-style hands { system: numeric; symbols: \"x\"; suffix: \" \"; }|@page :left { margin: 2in 1in 1in; }");
        // Disabling; the element's own `disabled`.
        check(&mut h, "var a = [s.disabled]; sh.disabled = true; a.push(sh.disabled, s.disabled); s.disabled = false; a.push(sh.disabled, document.getElementById('t').disabled, (document.getElementById('t').disabled = true, document.getElementById('t').disabled)); a.join('|')",
            "false|true|true|false|false|false");
        // Constructed sheets and the document's adopted ones.
        check(&mut h, "var c = new CSSStyleSheet({ media: 'print', disabled: true }), c2 = new CSSStyleSheet(); class Mine extends CSSStyleSheet {}; var c3 = new Mine(); \
            [c instanceof CSSStyleSheet, c.media.mediaText, c.disabled, String(c.ownerNode), String(c.href), String(c.title), c.cssRules.length, c2.disabled, JSON.stringify(c2.media.mediaText), c3 instanceof Mine, c3 instanceof CSSStyleSheet, \
            (c.replaceSync('@import url(x.css); .r { color: red } @media print { .p { top: 0 } }'), c.cssRules.length), c.cssRules[0].cssText, c.cssRules[0].parentStyleSheet === c, errs(() => c.insertRule('@import url(y.css);')), c.insertRule('.i{}', 2), \
            errs(() => sh.replaceSync('')), errs(() => new CSSStyleSheet({ baseURL: 'http://[' })), errs(() => new CSSStyleSheet(5)), c.replace('.x{}') instanceof Promise, c.cssRules.length, c.cssRules[0].selectorText, sh.replace('') instanceof Promise].join('|')",
            "true|print|true|null|null|null|0|false|\"\"|true|true|2|.r { color: red; }|true|SyntaxError|2|NotAllowedError|NotAllowedError|TypeError|true|1|.x|true");
        check(&mut h, "var ad = document.adoptedStyleSheets; var a = [Array.isArray(ad), ad.length, ad === document.adoptedStyleSheets]; document.adoptedStyleSheets = [c, c2]; a.push(ad.length, ad[0] === c, document.adoptedStyleSheets === ad); ad.push(c3); a.push(ad.length, ad[2] === c3); \
            a.push(errs(() => ad.push(sh)), errs(() => ad.push({})), errs(() => { document.adoptedStyleSheets = [sh] }), errs(() => { document.adoptedStyleSheets = 5 }), ad.length); ad.pop(); ad.length = 1; a.push(ad.length, ad[0] === c, document.styleSheets.length); \
            document.adoptedStyleSheets = []; a.push(ad.length); a.join('|')",
            "true|0|true|2|true|true|3|true|NotAllowedError|TypeError|NotAllowedError|TypeError|3|1|true|1|0");
        // A sheet whose element left the document keeps its rules and has
        // no owner; the element has no sheet.
        check(&mut h, "s.remove(); [String(s.sheet), String(sh.ownerNode), sh.cssRules === R, R.length, st.parentStyleSheet === sh, document.styleSheets.length, String(document.styleSheets[0]), s.disabled].join('|')",
            "null|null|true|14|true|0|undefined|false");
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n\n"));
    }

    // ----- "Working sites first" line 7 -----

    fn eval(h: &mut ScriptHost, src: &str) -> String {
        match h.eval_to_string(src) {
            Ok(s) => s.trim_matches('"').to_owned(),
            Err(e) => format!("threw {e}"),
        }
    }

    #[test]
    fn headers_request_and_response_objects() {
        let mut h = host();
        assert_eq!(
            eval(&mut h, "var hd = new Headers({'Content-Type': 'text/plain', 'X-A': ' 1 '}); hd.append('x-a', '2'); hd.append('Set-Cookie', 'a=1'); hd.append('Set-Cookie', 'b=2'); \
                          [hd.get('content-type'), hd.get('X-A'), hd.has('x-b'), String(hd.get('nope')), [...hd].map(p => p.join('=')).join('&'), [...hd.keys()].join(','), hd.getSetCookie().length, \
                           Object.prototype.toString.call(hd.entries()), typeof hd[Symbol.iterator]].join('|')"),
            "text/plain|1, 2|false|null|content-type=text/plain&set-cookie=a=1&set-cookie=b=2&x-a=1, 2|content-type,set-cookie,set-cookie,x-a|2|[object Headers Iterator]|function"
        );
        // set, delete, forEach, a sequence of pairs, another Headers; bad names and values throw.
        assert_eq!(
            eval(&mut h, "var h2 = new Headers([['a', '1'], ['B', '2']]); h2.set('A', '3'); h2.delete('b'); var seen = []; new Headers(h2).forEach((v, k, o) => seen.push(k + ':' + v + ':' + (o instanceof Headers))); \
                          var errs = []; for (var f of [() => new Headers([['a']]), () => h2.append('a b', '1'), () => h2.set('a', 'x\\ny'), () => new Headers(null), () => h2.get('')]) { try { f(); errs.push('ok') } catch (e) { errs.push(e.name) } } \
                          [seen.join(','), errs.join(',')].join('|')"),
            "a:3:true|TypeError,TypeError,TypeError,TypeError,TypeError"
        );
        assert_eq!(
            eval(&mut h, "var r = new Request('/x?y#z', {method: 'post', body: 'hi', headers: [['A', 'b'], ['Cookie', 'c'], ['Sec-X', '1']], credentials: 'include', cache: 'no-store', redirect: 'manual'}); \
                          [r.url, r.method, r.headers.get('content-type'), r.headers.get('a'), r.headers.has('cookie'), r.headers.has('sec-x'), r.mode, r.credentials, r.cache, r.redirect, r.bodyUsed, r.referrer, r.destination, r.duplex, r instanceof Request].join('|')"),
            "https://example.test/x?y#z|POST|text/plain;charset=UTF-8|b|false|false|cors|include|no-store|manual|false|about:client||half|true"
        );
        assert_eq!(
            eval(&mut h, "var errs = []; for (var f of [() => new Request('/x', {body: 'x'}), () => new Request('/x', {mode: 'navigate'}), () => new Request('https://u:p@h.test/'), () => new Request('/x', {method: 'TRACE'}), \
                          () => new Request('/x', {method: 'a b'}), () => new Request('/x', {cache: 'only-if-cached'}), () => new Request('/x', {mode: 'no-cors', method: 'PUT'}), () => new Request('/x', {credentials: 'nope'}), () => new Request('http://[bad'), () => new Request('/x', {window: 1})]) \
                          { try { f(); errs.push('ok') } catch (e) { errs.push(e.name) } } errs.join(',')"),
            "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError"
        );
        // A request from a request takes its body; a clone shares it.
        assert_eq!(
            eval(&mut h, "var r2 = new Request(r, {headers: {'X': 'y'}}); var c = r2.clone(); \
                          [r.bodyUsed, r2.bodyUsed, r2.method, r2.credentials, r2.headers.get('x'), r2.headers.has('a'), c.url === r2.url, c !== r2, new Request('/q', {mode: 'no-cors', headers: {'X-Custom': '1', 'Accept': 'a/b'}}).headers.has('x-custom')].join('|')"),
            "true|false|POST|include|y|false|true|true|false"
        );
        assert_eq!(
            eval(&mut h, "var s = new Response('body', {status: 201, statusText: 'Made', headers: {'X': 'y'}}); \
                          [s.status, s.ok, s.statusText, s.headers.get('x'), s.headers.get('content-type'), s.type, JSON.stringify(s.url), s.redirected, s.bodyUsed, \
                           Response.error().type, Response.error().status, Response.redirect('/to', 301).headers.get('location'), Response.redirect('/to').status, \
                           Response.json({a: 1}).headers.get('content-type'), new Response().status, new Response(null, {status: 204}).ok].join('|')"),
            "201|true|Made|y|text/plain;charset=UTF-8|default|\\\"\\\"|false|false|error|0|https://example.test/to|302|application/json|200|true"
        );
        assert_eq!(
            eval(&mut h, "var errs = []; for (var f of [() => new Response('', {status: 99}), () => new Response('', {status: 600}), () => new Response('x', {status: 204}), () => new Response('', {statusText: 'a\\nb'}), () => Response.redirect('/x', 200), \
                          () => Response.error().headers.set('a', 'b'), () => Response.json(1n)]) { try { f(); errs.push('ok') } catch (e) { errs.push(e.name) } } errs.join(',')"),
            "RangeError,RangeError,TypeError,TypeError,RangeError,TypeError,TypeError"
        );
        // Bodies: read once, in each form; a clone reads the same bytes.
        h.run_script(
            "var out = []; var s2 = s.clone(); \
             s.text().then(t => { out.push(t + ':' + s.bodyUsed); return s.text(); }).catch(e => out.push(e.name)); \
             s2.arrayBuffer().then(b => out.push('ab' + b.byteLength)); \
             new Response(new Uint8Array([104, 105])).bytes().then(b => out.push(b instanceof Uint8Array ? 'u8:' + b[1] : 'no')); \
             Response.json({a: [1, 'é']}).json().then(v => out.push(JSON.stringify(v))); \
             new Response('{bad').json().catch(e => out.push(e.name)); \
             new Response().text().then(t => out.push('empty' + t.length)); \
             r2.text().then(t => out.push('req:' + t));",
        );
        assert_eq!(
            eval(&mut h, "out.sort().join('|')"),
            "SyntaxError|TypeError|ab4|body:true|empty0|req:hi|u8:105|{\\\"a\\\":[1,\\\"é\\\"]}"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    fn head(status: u16, headers: &[(&str, &str)], url_text: &str) -> NetResponseHead {
        NetResponseHead {
            status,
            status_text: "OK".to_owned(),
            headers: headers.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
            url: url(url_text),
            redirected: false,
            kind: ResponseKind::Basic,
        }
    }

    #[test]
    fn fetch_settles_with_the_head_and_its_body_follows() {
        let mut h = host();
        h.run_script(
            "var out = []; \
             fetch('/data?q=1', {method: 'POST', body: 'q', headers: {'X-A': '1'}}).then(r => { out.push([r.status, r.statusText, r.ok, r.headers.get('x-y'), r.url, r.type, r.bodyUsed].join(' ')); return r.text(); }).then(t => out.push(t)).catch(e => out.push('failed ' + e.name)); \
             fetch('/gone').then(r => out.push('no')).catch(e => out.push('failed ' + e.name + ' ' + (e instanceof TypeError))); \
             fetch('/cut').then(r => r.json()).catch(e => out.push('cut ' + e.name)); \
             fetch('http://[bad').catch(e => out.push('bad ' + e.name)); \
             fetch(new Request('/again', {method: 'PUT', body: 'b'})).then(r => r.arrayBuffer()).then(b => out.push('again ' + b.byteLength));",
        );
        let ops = h.take_net_ops();
        let requests: Vec<&NetRequest> = ops
            .iter()
            .map(|op| match op {
                NetOp::Start(r) => r,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(requests.len(), 4, "the bad URL never reaches the network");
        let first = requests[0];
        assert_eq!(first.url.as_str(), "https://example.test/data?q=1");
        assert_eq!((first.method.as_str(), first.body.as_deref()), ("POST", Some(&b"q"[..])));
        assert_eq!((first.mode, first.credentials, first.cache, first.redirect), (RequestMode::Cors, CredentialsMode::SameOrigin, RequestCache::Default, RedirectMode::Follow));
        assert!(first.headers.iter().any(|(k, v)| k == "X-A" && v == "1"));
        assert!(first.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v == "text/plain;charset=UTF-8"));
        assert_eq!(requests[3].method, "PUT");
        assert_eq!(eval(&mut h, "out.join('|')"), "bad TypeError", "only the request that could not be made has settled");
        let ids: Vec<u64> = requests.iter().map(|r| r.id).collect();
        // The head settles the fetch; the text waits for the body's end.
        h.net_response(ids[0], head(200, &[("x-y", "v")], "https://example.test/data?q=1"));
        assert_eq!(eval(&mut h, "out.length + ':' + out[1]"), "2:200 OK true v https://example.test/data?q=1 basic false");
        h.net_data(ids[0], b"hel".to_vec());
        h.net_data(ids[0], b"lo".to_vec());
        assert_eq!(eval(&mut h, "out.length"), "2");
        h.net_done(ids[0]);
        assert_eq!(eval(&mut h, "out[2]"), "hello");
        // A failure before the head rejects the fetch; one in the body
        // rejects the read.
        h.net_failed(ids[1], NetFailure::Network("refused".to_owned()));
        assert_eq!(eval(&mut h, "out[3]"), "failed TypeError true");
        h.net_response(ids[2], head(200, &[], "https://example.test/cut"));
        h.net_data(ids[2], b"{".to_vec());
        h.net_failed(ids[2], NetFailure::Network("reset".to_owned()));
        assert_eq!(eval(&mut h, "out[4]"), "cut TypeError");
        h.net_response(ids[3], head(200, &[], "https://example.test/again"));
        h.net_data(ids[3], vec![0; 7]);
        h.net_done(ids[3]);
        assert_eq!(eval(&mut h, "out[5]"), "again 7");
        // An opaque response shows nothing.
        h.run_script("fetch('https://other.test/x', {mode: 'no-cors'}).then(r => out.push([r.type, r.status, r.ok, JSON.stringify(r.url), [...r.headers].length, r.body === undefined].join(' ')));");
        let ops = h.take_net_ops();
        let NetOp::Start(request) = &ops[0] else { panic!("a request") };
        assert_eq!(request.mode, RequestMode::NoCors);
        let mut opaque = head(200, &[("x", "y")], "https://other.test/x");
        opaque.kind = ResponseKind::Opaque;
        h.net_response(request.id, opaque);
        h.net_done(request.id);
        assert_eq!(eval(&mut h, "out[6]"), "opaque 0 false \\\"\\\" 0 true");
        // A beacon: a POST with credentials nobody waits for; too much data is refused.
        assert_eq!(eval(&mut h, "[navigator.sendBeacon('/beacon', 'hi'), navigator.sendBeacon('/big', new Uint8Array(70000))].join(' ')"), "true false");
        let ops = h.take_net_ops();
        assert_eq!(ops.len(), 1);
        let NetOp::Start(beacon) = &ops[0] else { panic!("a request") };
        assert_eq!(
            (beacon.url.path(), beacon.method.as_str(), beacon.mode, beacon.credentials, beacon.body.as_deref()),
            ("/beacon", "POST", RequestMode::NoCors, CredentialsMode::Include, Some(&b"hi"[..]))
        );
        h.net_response(beacon.id, head(204, &[], "https://example.test/beacon"));
        h.net_done(beacon.id);
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    struct FakeSync;

    impl SyncNet for FakeSync {
        fn fetch(&self, request: NetRequest) -> Result<(NetResponseHead, Vec<u8>), NetFailure> {
            if request.url.path() == "/fail" {
                return Err(NetFailure::Network("no".to_owned()));
            }
            let body = format!("{} {}", request.method, request.url.path()).into_bytes();
            Ok((
                NetResponseHead {
                    status: 200,
                    status_text: "OK".to_owned(),
                    headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
                    url: request.url,
                    redirected: false,
                    kind: ResponseKind::Basic,
                },
                body,
            ))
        }
    }

    #[test]
    fn xml_http_request_states_events_and_responses() {
        let mut h = host();
        h.set_sync_net(Rc::new(FakeSync));
        h.run_script(
            "var log = []; var x = new XMLHttpRequest(); \
             x.onreadystatechange = function (e) { log.push('rs' + x.readyState + (this === x && e.target === x ? '' : '!')); }; \
             ['loadstart', 'progress', 'load', 'loadend', 'error', 'abort', 'timeout'].forEach(k => x.addEventListener(k, e => log.push(k + ':' + e.loaded + '/' + e.total + (e.lengthComputable ? 'c' : '') + (e instanceof ProgressEvent ? '' : '!')))); \
             x.onload = () => log.push('onload'); \
             x.open('get', '/x?1'); x.setRequestHeader('X-A', '1'); x.setRequestHeader('x-a', '2'); x.setRequestHeader('Cookie', 'no'); x.send('ignored for GET');",
        );
        assert_eq!(
            eval(&mut h, "[x instanceof XMLHttpRequestEventTarget, x instanceof EventTarget, x.upload instanceof XMLHttpRequestUpload, x.upload === x.upload, XMLHttpRequest.DONE, x.OPENED, x.readyState, x.status, JSON.stringify(x.responseText), String(x.responseXML), x.responseType, x.timeout, x.withCredentials].join('|')"),
            "true|true|true|true|4|1|1|0|\\\"\\\"|null||0|false"
        );
        let ops = h.take_net_ops();
        let NetOp::Start(request) = &ops[0] else { panic!("a request") };
        assert_eq!((request.method.as_str(), request.url.as_str(), request.body.as_deref()), ("GET", "https://example.test/x?1", None));
        assert_eq!(request.headers, vec![("X-A".to_owned(), "1, 2".to_owned())]);
        assert_eq!((request.mode, request.credentials, request.force_preflight), (RequestMode::Cors, CredentialsMode::SameOrigin, false));
        let id = request.id;
        h.net_response(id, head(200, &[("Content-Length", "5"), ("Content-Type", "text/plain"), ("x-b", "1"), ("X-B", "2")], "https://example.test/x?1#f"));
        assert_eq!(eval(&mut h, "[x.readyState, x.status, x.statusText, x.getResponseHeader('X-B'), String(x.getResponseHeader('nope')), x.responseURL].join('|')"), "2|200|OK|1, 2|null|https://example.test/x?1");
        h.net_data(id, b"hel".to_vec());
        assert_eq!(eval(&mut h, "x.readyState + x.responseText"), "3hel");
        h.net_data(id, b"lo".to_vec());
        h.net_done(id);
        assert_eq!(
            eval(&mut h, "log.join(' ')"),
            "rs1 loadstart:0/0 rs2 rs3 progress:3/5c progress:5/5c rs4 load:5/5c onload loadend:5/5c"
        );
        assert_eq!(
            eval(&mut h, "[x.readyState, x.response, x.responseText, JSON.stringify(x.getAllResponseHeaders()), 'end'].join('|')"),
            "4|hello|hello|\\\"content-length: 5\\\\r\\\\ncontent-type: text/plain\\\\r\\\\nx-b: 1, 2\\\\r\\\\n\\\"|end"
        );
        // Wrong states throw; json and arraybuffer responses; the upload's events; abort and errors.
        assert_eq!(
            eval(&mut h, "var errs = []; var y = new XMLHttpRequest(); for (var f of [() => y.send(), () => y.setRequestHeader('a', 'b'), () => y.open('TRACE', '/'), () => y.open('a b', '/'), () => y.open('GET', 'http://[bad'), () => { y.open('GET', '/'); y.setRequestHeader('a b', 'c'); }, \
                          () => { y.responseType = 'json'; y.responseText; }, () => { y.open('GET', '/', false); }, () => XMLHttpRequest()]) { try { f(); errs.push('ok') } catch (e) { errs.push(e.name) } } errs.join(',')"),
            "InvalidStateError,InvalidStateError,SecurityError,SyntaxError,SyntaxError,SyntaxError,InvalidStateError,InvalidAccessError,TypeError"
        );
        h.take_net_ops();
        h.run_script(
            "log = []; var j = new XMLHttpRequest(); j.responseType = 'json'; j.withCredentials = true; j.timeout = 500; \
             j.upload.onprogress = e => log.push('up-progress:' + e.loaded + '/' + e.total); j.upload.addEventListener('loadend', e => log.push('up-loadend')); j.upload.onloadstart = e => log.push('up-loadstart:' + e.total); \
             j.onloadend = () => log.push('loadend ' + JSON.stringify(j.response) + ' ' + (j.response === j.response)); \
             j.open('POST', 'https://other.test/api'); j.setRequestHeader('Content-Type', 'application/json; charset=latin1'); j.send('{\"a\":1}');",
        );
        let ops = h.take_net_ops();
        let NetOp::Start(request) = &ops[0] else { panic!("a request") };
        assert_eq!((request.credentials, request.force_preflight, request.timeout), (CredentialsMode::Include, true, Some(Duration::from_millis(500))));
        assert_eq!(request.headers, vec![("Content-Type".to_owned(), "application/json;charset=UTF-8".to_owned())]);
        assert_eq!(request.body.as_deref(), Some(&b"{\"a\":1}"[..]));
        let id = request.id;
        assert_eq!(eval(&mut h, "String(j.response)"), "null");
        h.net_response(id, head(200, &[], "https://other.test/api"));
        h.net_data(id, b"{\"b\":[2]}".to_vec());
        h.net_done(id);
        assert_eq!(eval(&mut h, "log.join(' ')"), "up-loadstart:7 up-progress:7/7 up-loadend loadend {\\\"b\\\":[2]} true");
        h.run_script(
            "log = []; var a = new XMLHttpRequest(); a.onreadystatechange = () => log.push('rs' + a.readyState); a.onabort = () => log.push('abort'); a.onerror = () => log.push('error'); a.ontimeout = () => log.push('timeout'); a.onloadend = () => log.push('loadend'); \
             a.open('GET', '/a'); a.send(); a.abort(); log.push('after ' + a.readyState + ' ' + a.status); \
             var e = new XMLHttpRequest(); e.onerror = () => log.push('e-error ' + e.readyState + ' ' + e.status + JSON.stringify(e.responseText)); e.open('GET', '/e'); e.send(); \
             var t = new XMLHttpRequest(); t.ontimeout = () => log.push('t-timeout'); t.onloadend = () => log.push('t-loadend'); t.timeout = 10; t.open('GET', '/t'); t.send();",
        );
        let ops = h.take_net_ops();
        let started: Vec<u64> = ops.iter().filter_map(|op| if let NetOp::Start(r) = op { Some(r.id) } else { None }).collect();
        assert!(ops.iter().any(|op| matches!(op, NetOp::Abort(id) if *id == started[0])), "the aborted request is cancelled");
        h.net_response(started[0], head(200, &[], "https://example.test/a"));
        h.net_failed(started[1], NetFailure::Network("down".to_owned()));
        h.net_failed(started[2], NetFailure::Timeout);
        assert_eq!(eval(&mut h, "log.join(' ')"), "rs1 rs4 abort loadend after 0 0 e-error 4 0\\\"\\\" t-timeout t-loadend");
        // Synchronous: done inside send(); a failure throws.
        assert_eq!(
            eval(&mut h, "log = []; var sy = new XMLHttpRequest(); sy.onreadystatechange = () => log.push('rs' + sy.readyState); sy.onload = () => log.push('load'); sy.open('PUT', '/sync', false); sy.send('b'); \
                          var threw = ''; var bad = new XMLHttpRequest(); bad.open('GET', '/fail', false); try { bad.send() } catch (err) { threw = err.name } \
                          [log.join(' '), sy.status, sy.responseText, threw, bad.readyState].join('|')"),
            "rs1 rs4 load|200|PUT /sync|NetworkError|4"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    // ----- "Working sites first" line 19f-1 -----

    #[test]
    fn blobs_and_files_hold_bytes_and_types() {
        let mut h = host();
        // The parts: strings, views (only their own bytes), buffers,
        // blobs, anything else by its string.
        assert_eq!(
            eval(&mut h, "var b = new Blob(['ab', new Uint8Array([99, 100]), new Blob(['ef']), 12, {toString() { return 'x'; }}, new Uint8Array([1, 2, 3, 4]).buffer, \
                          new DataView(new Uint8Array([71, 72, 73]).buffer, 1, 1), new Uint16Array([0x4a4b, 0x4c4d]).subarray(1)], {type: 'Text/Plain'}); \
                          [b.size, b.type, b instanceof Blob, Object.prototype.toString.call(b), Blob.length, File.length, Object.getPrototypeOf(File.prototype) === Blob.prototype, \
                           Object.getPrototypeOf(File) === Blob, Object.keys(Blob.prototype).join(), Object.keys(File.prototype).join(), typeof Blob.prototype.stream].join('|')"),
            "16|text/plain|true|[object Blob]|0|2|true|true|size,type,slice,text,arrayBuffer,bytes|name,lastModified,webkitRelativePath|undefined"
        );
        // What is no sequence, a bad dictionary, a bad enum value, a call
        // without `new`, a part that has no string, too few arguments.
        assert_eq!(
            eval(&mut h, "var errs = []; for (var f of [() => new Blob('abc'), () => new Blob(null), () => new Blob(5), () => new Blob({}), () => Blob(), () => new Blob([], 5), \
                          () => new Blob([], {endings: 'bogus'}), () => new Blob([Symbol()]), () => new File([]), () => new File(), () => File([], 'a'), () => new File('a', 'b'), \
                          () => new File([], 'a', {endings: 'x'}), () => Object.getOwnPropertyDescriptor(Blob.prototype, 'size').get.call({}), \
                          () => Object.getOwnPropertyDescriptor(File.prototype, 'name').get.call(new Blob()), () => Blob.prototype.slice.call({})]) \
                          { try { f(); errs.push('ok') } catch (e) { errs.push(e.name) } } errs.join(',')"),
            "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError"
        );
        // No parts, no options; any iterable is a sequence (a typed
        // array's numbers become their strings).
        assert_eq!(
            eval(&mut h, "[new Blob().size, new Blob(undefined).size, new Blob([], null).size, new Blob([], undefined).type === '', new Blob(new Uint8Array([1, 23])).size, \
                          new Blob(new Set(['a', 'bc'])).size, new Blob([null, undefined, true]).size, new Blob(['\\ud800']).size, new Blob(['é€']).size].join('|')"),
            "0|0|0|true|3|3|17|3|5"
        );
        // The type: lower case, or nothing when any character is outside
        // U+0020 to U+007E.
        assert_eq!(
            eval(&mut h, "[new Blob([], {type: 'A/B;C=D'}).type, new Blob([], {type: 't\\u00e9xt/x'}).type === '', new Blob([], {type: 'a\\tb'}).type === '', new Blob([], {type: null}).type, \
                          new Blob([], {type: undefined}).type === '', new Blob([], {type: ' x '}).type].join('|')"),
            "a/b;c=d|true|true|null|true| x "
        );
        // The arguments are converted left to right, the dictionary's
        // members in order; a part is converted when the iteration reaches it.
        assert_eq!(
            eval(&mut h, "var seen = []; var opts = { get type() { seen.push('type'); return ''; }, get endings() { seen.push('endings'); return 'transparent'; }, get lastModified() { seen.push('lastModified'); return 1; } }; \
                          new Blob([{toString() { seen.push('part'); return 'a'; }}], opts); seen.push('/'); \
                          new File([{toString() { seen.push('part'); return 'a'; }}], {toString() { seen.push('name'); return 'n'; }}, opts); seen.join()"),
            "part,endings,type,/,part,name,endings,type,lastModified"
        );
        assert_eq!(
            eval(&mut h, "var arr = ['a', {toString() { arr.push('late'); return 'b'; }}]; var buf = new Uint8Array([65, 66]); \
                          var grown = new Blob(arr); var copy = new Blob([buf, {toString() { buf[0] = 90; return ''; }}]); buf[1] = 90; \
                          var out = []; grown.text().then(t => out.push(t)); copy.text().then(t => out.push(t)); grown.size"),
            "6"
        );
        assert_eq!(eval(&mut h, "out.join()"), "ablate,AB", "the array as it grew; the buffer as it was when its turn came");
        // The iteration protocol itself: a conversion that throws does not
        // close the iterator; a generator; a constructor inside a part's
        // conversion; iterators that are none; shared memory is refused.
        assert_eq!(
            eval(&mut h, "var calls = []; var iter = { [Symbol.iterator]() { return { next() { calls.push('next'); return {done: false, value: {toString() { throw new RangeError('boom'); }}}; }, return() { calls.push('return'); return {}; } }; } }; \
                          var thrown = ''; try { new Blob(iter) } catch (e) { thrown = e.name } \
                          var gen = new Blob((function* () { yield 'a'; yield new Blob(['b', new Blob(['c'])]); })()); \
                          var nested = new Blob(['x', {toString() { return String(new Blob(['inner']).size); }}, 'yz']); \
                          var names = fs => fs.map(f => { try { f(); return 'ok' } catch (e) { return e.name } }).join(); \
                          var shared = typeof SharedArrayBuffer === 'undefined' ? 'TypeError,TypeError,TypeError' : names([() => new Blob([new SharedArrayBuffer(2)]), () => new Blob([new Uint8Array(new SharedArrayBuffer(2))]), () => new File([new DataView(new SharedArrayBuffer(2))], 'n')]); \
                          [thrown, calls.join(), gen.size, nested.size, shared, names([() => new Blob({[Symbol.iterator]: 5}), () => new Blob({[Symbol.iterator]() { return 5; }}), () => new Blob({[Symbol.iterator]() { return { next() { return 5; } }; }}), \
                           () => new Blob({[Symbol.iterator]() { return {}; }}), () => new Blob({[Symbol.iterator]: null})])].join('|')"),
            "RangeError|next|3|4|TypeError,TypeError,TypeError|TypeError,TypeError,TypeError,TypeError,TypeError"
        );
        // Line endings: as given, or the platform's.
        let native = if cfg!(windows) { "10" } else { "7" };
        assert_eq!(
            eval(&mut h, "[new Blob(['a\\nb\\r\\nc\\rd']).size, new Blob(['a\\nb\\r\\nc\\rd'], {endings: 'transparent'}).size, new Blob(['a\\nb\\r\\nc\\rd', new Uint8Array([10])], {endings: 'native'}).size - 1].join('|')"),
            format!("8|8|{native}")
        );
        // slice(): clamped, negative from the end, rounded to even, the
        // type its own; a slice of a slice; a file's slice is a Blob.
        h.run_script(
            "var s = new Blob(['0123456789'], {type: 'a/b'}); var texts = []; \
             var cuts = [s.slice(2, 5), s.slice(-3), s.slice(4, -4), s.slice(8, 2), s.slice(), s.slice(1.5, 3.5), s.slice(2.5), s.slice(NaN, null), s.slice(0, 100), s.slice('3', '5'), \
                         s.slice(2, 8).slice(1, 3), s.slice(-100, 1), s.slice(undefined, 2), s.slice(-Infinity, Infinity), s.slice(2, 8).slice(-2)]; \
             Promise.all(cuts.map(c => c.text())).then(all => texts = all);",
        );
        assert_eq!(
            eval(&mut h, "texts.map(t => '[' + t + ']').join('')"),
            "[234][789][45][][0123456789][23][23456789][][0123456789][34][34][0][01][0123456789][67]"
        );
        assert_eq!(
            eval(&mut h, "var fl = new File(['abc'], 'n'); [s.slice(0, 1).type === '', s.slice(0, 1, 'X/Y').type, s.slice(0, 1, '\\u00e9').type === '', s.slice(0, 1, undefined).type === '', \
                          s.slice(0, 1, null).type, cuts[0].size, cuts[3].size, fl.slice(1) instanceof File, fl.slice(1) instanceof Blob, s.size, s.type].join('|')"),
            "true|x/y|true|true|null|3|0|false|true|10|a/b"
        );
        // The reads: text (a byte order mark dropped, bad bytes replaced),
        // an ArrayBuffer, a Uint8Array; each a fresh copy; a wrong
        // receiver rejects.
        h.run_script(
            "var reads = []; var bom = new Blob([new Uint8Array([0xEF, 0xBB, 0xBF, 0x61, 0xFF, 0x62])]); \
             bom.text().then(t => reads.push('text:' + t.length + ':' + t.charCodeAt(1).toString(16))); \
             bom.arrayBuffer().then(a => reads.push('buffer:' + (a instanceof ArrayBuffer) + ':' + a.byteLength)); \
             bom.bytes().then(u => reads.push('bytes:' + (u instanceof Uint8Array) + ':' + u.length + ':' + u[0])); \
             s.slice(1, 3).arrayBuffer().then(a => reads.push('cut:' + new Uint8Array(a).join())); \
             Promise.all([s.bytes(), s.bytes()]).then(([x, y]) => { x[0] = 1; reads.push('fresh:' + (x !== y) + ':' + y[0]); }); \
             Blob.prototype.text.call({}).catch(e => reads.push('wrong:' + e.name)); \
             var p = s.text(); reads.push('promise:' + (p instanceof Promise));",
        );
        assert_eq!(
            eval(&mut h, "reads.sort().join('|')"),
            "buffer:true:6|bytes:true:6:239|cut:49,50|fresh:true:48|promise:true|text:3:fffd|wrong:TypeError"
        );
        // File: a name, a time, a blob's everything; subclasses.
        assert_eq!(
            eval(&mut h, "var f = new File(['abc', new Blob(['d'])], 'a/b.txt', {type: 'Text/X', lastModified: 1234.9}); \
                          class Mine extends Blob { get twice() { return this.size * 2; } } class MyFile extends File {} var m = new Mine(['abc']); var mf = new MyFile(['a'], 'mf'); \
                          [f.name, f.size, f.type, f.lastModified, f.webkitRelativePath === '', f instanceof Blob, f instanceof File, Object.prototype.toString.call(f), \
                           Math.abs(new File([], 'x').lastModified - Date.now()) < 60000, new File([], 'x', {lastModified: -5}).lastModified, new File([], 'x', {lastModified: NaN}).lastModified, \
                           new File([], 'x', {lastModified: '77'}).lastModified, new File([], 'x', {lastModified: undefined}).lastModified > 0, new File([], '\\ud800').name === '\\ufffd', new File([], 5).name, \
                           m instanceof Mine, m.twice, mf instanceof MyFile && mf instanceof File, mf.name, b instanceof File].join('|')"),
            "a/b.txt|4|text/x|1234|true|true|true|[object File]|true|-5|0|77|true|true|5|true|6|true|mf|false"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    #[test]
    fn blobs_are_bodies_and_form_data_values() {
        let mut h = host();
        // A body's content type: a blob's type when it has one, the form
        // encoding for URLSearchParams, multipart for FormData; an
        // author's header stands.
        assert_eq!(
            eval(&mut h, "var typed = new Blob(['hi'], {type: 'a/b'}); var plain = new Blob(['hi']); var post = body => new Request('/u', {method: 'POST', body}); \
                          [post(typed).headers.get('content-type'), String(post(plain).headers.get('content-type')), new Response(typed).headers.get('content-type'), \
                           String(new Response(plain).headers.get('content-type')), new Response(new URLSearchParams({a: '1 2'})).headers.get('content-type'), \
                           new Request('/u', {method: 'POST', body: typed, headers: {'Content-Type': 'x/y'}}).headers.get('content-type'), \
                           new Response(new File(['x'], 'n', {type: 'text/css'})).headers.get('content-type')].join('|')"),
            "a/b|null|a/b|null|application/x-www-form-urlencoded;charset=UTF-8|x/y|text/css"
        );
        // FormData: a blob becomes a File named "blob", a file name makes
        // a new File, a File with none stays the same object.
        assert_eq!(
            eval(&mut h, "var fd = new FormData(); var bl = new Blob(['abc'], {type: 't/x'}); var fl = new File(['de'], 'orig.txt', {type: 't/y', lastModified: 5}); \
                          fd.append('a', bl); fd.append('b', fl); fd.append('c', fl, 'other.txt'); fd.set('d', bl, 'named.bin'); fd.append('e', 'text'); fd.append('g', bl, undefined); \
                          var a = fd.get('a'), c = fd.get('c'); \
                          [a instanceof File, a.name, a.type, a.size, a !== bl, fd.get('a') === a, fd.get('b') === fl, c !== fl, c instanceof File, c.name, c.lastModified, c.type, c.size, fd.get('d').name, \
                           typeof fd.get('e'), fd.get('g').name, [...fd.values()].map(v => typeof v === 'string' ? v : v.name).join(), fd.getAll('b')[0] === fl, [...fd].length, \
                           Object.prototype.toString.call([...fd.entries()][0][1])].join('|')"),
            "true|blob|t/x|3|true|true|true|true|true|other.txt|5|t/y|2|named.bin|string|blob|blob,orig.txt,other.txt,named.bin,text,blob|true|6|[object File]"
        );
        assert_eq!(
            eval(&mut h, "var errs = []; for (var f of [() => fd.append('x', 'str', 'name'), () => fd.append('x', {}, 'n'), () => fd.set('x', 'str', undefined), () => fd.append('x')]) \
                          { try { f(); errs.push('ok') } catch (e) { errs.push(e.name) } } var seen = []; fd.forEach((v, k) => seen.push(k + ':' + (v instanceof File))); \
                          fd.set('a', 'now text'); fd.delete('g'); [errs.join(), seen.join(), fd.get('a'), fd.has('g'), fd.has('x')].join('|')"),
            "TypeError,TypeError,TypeError,TypeError|a:true,b:true,c:true,d:true,e:false,g:true|now text|false|false"
        );
        // The reads of a body as a blob: its type is the MIME type of the
        // headers, serialized; the body is used.
        h.run_script(
            "var out = []; var show = (tag, blob) => out.push(tag + ':' + (blob instanceof Blob) + ':' + (blob instanceof File) + ':' + blob.size + ':[' + blob.type + ']'); \
             var html = new Response('abc', {headers: {'Content-Type': 'Text/HTML; Charset=\"utf-8\"'}}); \
             html.blob().then(x => { show('1html', x); return html.blob(); }).catch(e => out.push('1used:' + e.name + ':' + html.bodyUsed)); \
             new Response('abc').blob().then(x => show('2text', x)); \
             new Response(new Uint8Array(2)).blob().then(x => show('3bytes', x)); \
             new Response().blob().then(x => show('4none', x)); \
             new Response(typed).blob().then(x => { show('5blob', x); return x.text(); }).then(t => out.push('5text:' + t)); \
             new Response('x', {headers: [['Content-Type', 'text/plain;charset=gbk'], ['Content-Type', 'text/plain']]}).blob().then(x => show('6two', x)); \
             new Response('x', {headers: {'Content-Type': 'bogus'}}).blob().then(x => show('7bad', x)); \
             post(new Blob(['rq'], {type: 'R/Q'})).blob().then(x => show('8request', x)); \
             new Response(new URLSearchParams([['a', '1 2'], ['b', 'é']])).text().then(t => out.push('9params:' + t)); \
             Response.prototype.blob.call({}).catch(e => out.push('wrong:' + e.name)); \
             var multi = new Response(fd); var ct = multi.headers.get('content-type'); multi.text().then(t => out.push('form:' + (t === expected(ct.split('boundary=')[1])))); \
             function expected(bd) { return ['--' + bd, 'Content-Disposition: form-data; name=\"a\"', '', 'now text', \
               '--' + bd, 'Content-Disposition: form-data; name=\"b\"; filename=\"orig.txt\"', 'Content-Type: t/y', '', 'de', \
               '--' + bd, 'Content-Disposition: form-data; name=\"c\"; filename=\"other.txt\"', 'Content-Type: t/y', '', 'de', \
               '--' + bd, 'Content-Disposition: form-data; name=\"d\"; filename=\"named.bin\"', 'Content-Type: t/x', '', 'abc', \
               '--' + bd, 'Content-Disposition: form-data; name=\"e\"', '', 'text', '--' + bd + '--', ''].join('\\r\\n'); }",
        );
        assert_eq!(
            eval(&mut h, "out.sort().join('|')"),
            "1html:true:false:3:[text/html;charset=utf-8]|1used:TypeError:true|2text:true:false:3:[text/plain;charset=UTF-8]|3bytes:true:false:2:[]|4none:true:false:0:[]|\
             5blob:true:false:2:[a/b]|5text:hi|6two:true:false:1:[text/plain;charset=gbk]|7bad:true:false:1:[]|8request:true:false:2:[r/q]|9params:a=1+2&b=%C3%A9|form:true|wrong:TypeError"
        );
        assert_eq!(eval(&mut h, "ct.startsWith('multipart/form-data; boundary=----WebKitFormBoundary')"), "true");
        // fetch(): a blob's bytes and type go out; the answer read as a
        // blob waits for the body's end.
        h.run_script(
            "out = []; fetch('/up', {method: 'POST', body: new Blob(['a', 'bc'], {type: 'up/load'})}).then(r => r.blob()).then(x => { show('fetched', x); return x.text(); }).then(t => out.push(t)); \
             fetch('/form', {method: 'POST', body: fd}); fetch('/params', {method: 'POST', body: new URLSearchParams('q=1')});",
        );
        let ops = h.take_net_ops();
        let requests: Vec<&NetRequest> = ops.iter().filter_map(|op| if let NetOp::Start(r) = op { Some(r) } else { None }).collect();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].body.as_deref(), Some(&b"abc"[..]));
        assert_eq!(requests[0].headers, vec![("Content-Type".to_owned(), "up/load".to_owned())]);
        let multipart = String::from_utf8(requests[1].body.clone().expect("a body")).expect("utf-8");
        let boundary = requests[1].headers[0].1.strip_prefix("multipart/form-data; boundary=").expect("multipart").to_owned();
        assert!(multipart.starts_with(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\nnow text\r\n")), "{multipart}");
        assert!(multipart.ends_with(&format!("--{boundary}--\r\n")), "{multipart}");
        assert_eq!(requests[2].body.as_deref(), Some(&b"q=1"[..]));
        assert_eq!(requests[2].headers, vec![("Content-Type".to_owned(), "application/x-www-form-urlencoded;charset=UTF-8".to_owned())]);
        let id = requests[0].id;
        h.net_response(id, head(200, &[("content-type", "image/PNG")], "https://example.test/up"));
        h.net_data(id, b"12".to_vec());
        assert_eq!(eval(&mut h, "out.length"), "0");
        h.net_data(id, b"A".to_vec());
        h.net_done(id);
        assert_eq!(eval(&mut h, "out.join('|')"), "fetched:true:false:3:[image/png]|12A");
        // A beacon carries a blob with its type; a type that is not
        // CORS-safelisted makes the request a CORS one.
        assert_eq!(
            eval(&mut h, "[navigator.sendBeacon('/b1', new Blob(['{}'], {type: 'application/json'})), navigator.sendBeacon('/b2', new Blob(['p'], {type: 'text/plain'})), navigator.sendBeacon('/b3', new Blob(['n'])), \
                          navigator.sendBeacon('/b4', fd), navigator.sendBeacon('/b5', new URLSearchParams('z=1'))].join()"),
            "true,true,true,true,true"
        );
        let ops = h.take_net_ops();
        let beacons: Vec<&NetRequest> = ops.iter().filter_map(|op| if let NetOp::Start(r) = op { Some(r) } else { None }).collect();
        assert_eq!(
            beacons.iter().map(|b| (b.mode, b.headers.first().map(|(_, v)| v.split(';').next().unwrap_or("").to_owned()))).collect::<Vec<_>>(),
            vec![
                (RequestMode::Cors, Some("application/json".to_owned())),
                (RequestMode::NoCors, Some("text/plain".to_owned())),
                (RequestMode::NoCors, None),
                (RequestMode::NoCors, Some("multipart/form-data".to_owned())),
                (RequestMode::NoCors, Some("application/x-www-form-urlencoded".to_owned())),
            ]
        );
        // XMLHttpRequest: a blob goes out with its type (an author's
        // charset is left alone for a body that is no string); a `blob`
        // response is a Blob of the final MIME type, the same object on
        // every read.
        h.run_script(
            "var x1 = new XMLHttpRequest(); x1.responseType = 'blob'; x1.open('POST', '/x1'); x1.send(new Blob(['q'], {type: 'a/b'})); \
             var x2 = new XMLHttpRequest(); x2.responseType = 'blob'; x2.open('POST', '/x2'); x2.setRequestHeader('Content-Type', 'text/plain;charset=latin1'); x2.send(new Blob(['q'], {type: 'a/b'})); \
             var x3 = new XMLHttpRequest(); x3.responseType = 'blob'; x3.open('POST', '/x3'); x3.overrideMimeType('Text/Weird; A=B'); x3.send(new Blob(['q'])); \
             var x4 = new XMLHttpRequest(); x4.responseType = 'blob'; x4.open('POST', '/x4'); x4.send(fd); \
             var x5 = new XMLHttpRequest(); x5.responseType = 'blob'; x5.open('POST', '/x5'); x5.send(new URLSearchParams('k=v'));",
        );
        let ops = h.take_net_ops();
        let sent: Vec<&NetRequest> = ops.iter().filter_map(|op| if let NetOp::Start(r) = op { Some(r) } else { None }).collect();
        assert_eq!(sent.len(), 5);
        assert_eq!(sent[0].headers, vec![("Content-Type".to_owned(), "a/b".to_owned())]);
        assert_eq!(sent[1].headers, vec![("Content-Type".to_owned(), "text/plain;charset=latin1".to_owned())]);
        assert_eq!(sent[2].headers, Vec::<(String, String)>::new());
        assert!(sent[3].headers[0].1.starts_with("multipart/form-data; boundary=----WebKitFormBoundary"));
        assert_eq!(sent[4].headers, vec![("Content-Type".to_owned(), "application/x-www-form-urlencoded;charset=UTF-8".to_owned())]);
        assert_eq!(sent[4].body.as_deref(), Some(&b"k=v"[..]));
        assert_eq!(eval(&mut h, "String(x1.response)"), "null", "nothing before the end");
        let answers: [&[(&str, &str)]; 5] = [&[("content-type", "Text/Plain; Charset=\"x-y\"")], &[], &[("content-type", "text/html")], &[("content-type", "bogus")], &[("content-type", "a/b, c/d")]];
        for (request, headers) in sent.iter().zip(answers) {
            h.net_response(request.id, head(200, headers, "https://example.test/x"));
            h.net_data(request.id, b"resp".to_vec());
            h.net_done(request.id);
        }
        assert_eq!(
            eval(&mut h, "[x1.response instanceof Blob, x1.response instanceof File, x1.response === x1.response, x1.response.size, x1.response.type, x2.response.type, x3.response.type, x4.response.type, x5.response.type].join('|')"),
            "true|false|true|4|text/plain;charset=x-y|text/xml|text/weird;a=B|text/xml|c/d"
        );
        h.run_script("out = []; x1.response.text().then(t => out.push(t));");
        assert_eq!(eval(&mut h, "out.join()"), "resp");
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    #[test]
    fn structured_clone_copies_blobs_and_transfers_buffers() {
        let mut h = host();
        // A Blob and a File are cloned as what they are, one clone per
        // object however often it is referenced.
        assert_eq!(
            eval(&mut h, "var b = new Blob(['abc'], {type: 't/x'}); var f = new File(['de'], 'n.txt', {type: 't/y', lastModified: 7}); \
                          var c = structuredClone({b, f, again: b, arr: [f], cut: b.slice(1)}); \
                          [c.b instanceof Blob, c.b instanceof File, c.b !== b, c.b.size, c.b.type, c.again === c.b, c.f instanceof File, c.f !== f, c.f.name, c.f.lastModified, c.f.type, c.f.size, \
                           c.arr[0] === c.f, c.cut.size, structuredClone.length, structuredClone.name, Object.prototype.toString.call(structuredClone(f)), Object.keys(c).join()].join('|')"),
            "true|false|true|3|t/x|true|true|true|n.txt|7|t/y|2|true|2|1|structuredClone|[object File]|b,f,again,arr,cut"
        );
        h.run_script("var texts = []; Promise.all([c.b.text(), c.f.text(), c.cut.text()]).then(all => texts = all);");
        assert_eq!(eval(&mut h, "texts.join()"), "abc,de,bc");
        // The language's own values as before: cycles, maps, dates, views.
        assert_eq!(
            eval(&mut h, "var o = {n: -0, u: undefined, d: new Date(5), re: /a/gi, big: 5n}; o.self = o; var m = structuredClone(new Map([[o, new Set([o])]])); var k = [...m.keys()][0]; \
                          var ab2 = new Uint8Array([9, 8]).buffer; var u = structuredClone({ab2, v: new Uint16Array(ab2)}); \
                          [k !== o, k.self === k, Object.is(k.n, -0), 'u' in k, k.d.getTime(), String(k.re), k.big === 5n, [...m.get(k)][0] === k, ab2.byteLength, u.ab2 !== ab2, u.v.buffer === u.ab2, u.v[0], \
                           structuredClone(undefined) === undefined, structuredClone(5, null), structuredClone('s', {}), structuredClone(null, undefined) === null].join('|')"),
            "true|true|true|true|5|/a/gi|true|true|2|true|true|2057|true|5|s|true"
        );
        // A transfer: the buffer's bytes move, the old one is detached,
        // a view over it follows.
        assert_eq!(
            eval(&mut h, "var ab = new Uint8Array([1, 2, 3]).buffer; var view = new Uint8Array(ab, 1); var t = structuredClone({ab, view}, {transfer: [ab]}); \
                          var alone = new ArrayBuffer(4); var kept = structuredClone(1, {transfer: new Set([alone])}); \
                          [ab.byteLength, view.length, t.ab.byteLength, t.ab !== ab, t.view.buffer === t.ab, t.view.length, t.view[0], alone.byteLength, kept].join('|')"),
            "0|0|3|true|true|2|2|0|1"
        );
        // What cannot be cloned or transferred; a failed clone transfers
        // nothing.
        assert_eq!(
            eval(&mut h, "var keep = new ArrayBuffer(2); var gone = new ArrayBuffer(2); structuredClone(0, {transfer: [gone]}); var twice = new ArrayBuffer(1); \
                          var names = fs => fs.map(f => { try { f(); return 'ok' } catch (e) { return e.name } }).join(); \
                          [names([() => structuredClone(), () => structuredClone(1, 5), () => structuredClone(1, {transfer: 5}), () => structuredClone(1, {transfer: [1]})]), \
                           names([() => structuredClone(1, {transfer: [{}]}), () => structuredClone(1, {transfer: [b]}), () => structuredClone(1, {transfer: [twice, twice]}), () => structuredClone(1, {transfer: [gone]}), \
                                  () => structuredClone(gone), () => structuredClone(() => 1, {transfer: [keep]}), () => structuredClone(Symbol()), () => structuredClone({p: Promise.resolve()})]), \
                           keep.byteLength, twice.byteLength].join('|')"),
            "TypeError,TypeError,TypeError,TypeError|DataCloneError,DataCloneError,DataCloneError,DataCloneError,DataCloneError,DataCloneError,DataCloneError,DataCloneError|2|1"
        );
        // A history state keeps a Blob and a File.
        assert_eq!(
            eval(&mut h, "history.pushState({b: new Blob(['hist'], {type: 'h/t'}), f, list: [b.slice(2)]}, ''); var s = history.state; \
                          [s.b instanceof Blob, s.b instanceof File, s.b.type, s.b.size, s.f instanceof File, s.f !== f, s.f.name, s.f.lastModified, s.f.type, s.list[0].size, history.state === s].join('|')"),
            "true|false|h/t|4|true|true|n.txt|7|t/y|1|true"
        );
        h.run_script("texts = []; Promise.all([s.b.text(), s.f.text(), s.list[0].text()]).then(all => texts = all);");
        assert_eq!(eval(&mut h, "texts.join()"), "hist,de,c");
        // FormData's names and values are scalar value strings.
        assert_eq!(
            eval(&mut h, "var fd = new FormData(); fd.append('\\ud800', 'a\\udc00'); fd.set('s\\udfff', 'v'); \
                          [[...fd.keys()][0] === '\\ufffd', fd.get('\\ufffd') === 'a\\ufffd', fd.has('\\ud800'), fd.getAll('\\ud801').length, fd.has('s\\ufffd')].join('|')"),
            "true|true|true|1|true"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    #[test]
    fn a_forms_file_entry_is_a_file() {
        let mut h = host();
        let doc = browser_dom::parse_html(
            b"<!DOCTYPE html><html><body><form id=f><input name=t value=v><input type=file name=up></form></body></html>",
        );
        h.lend_document(doc, false, Default::default());
        // No file is selected: an empty File with no name (HTML's
        // "construct the entry list"); the `formdata` event sees it and
        // what a listener appends goes on.
        assert_eq!(
            eval(&mut h, "var form = document.getElementById('f'); var seen = []; \
                          form.addEventListener('formdata', e => { var u = e.formData.get('up'); seen.push(u instanceof File, u.size); e.formData.append('more', new Blob(['xyz'], {type: 'm/n'}), 'm.bin'); }); \
                          var fd = new FormData(form); var up = fd.get('up'); var more = fd.get('more'); \
                          [fd.get('t'), up instanceof File, up.name === '', up.type, up.size, fd.get('up') === up, more.name, more.type, more.size, seen.join(), [...fd.keys()].join()].join('|')"),
            "v|true|true|application/octet-stream|0|true|m.bin|m/n|3|true,0|t,up,more"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// Key/value pairs in insertion order.
    type Pairs = Vec<(Vec<u16>, Vec<u16>)>;

    #[derive(Default)]
    struct FakeStorage {
        areas: RefCell<HashMap<StorageArea, Pairs>>,
    }

    impl StorageAccess for FakeStorage {
        fn keys(&self, area: StorageArea) -> Vec<Vec<u16>> {
            self.areas.borrow().get(&area).map(|a| a.iter().map(|(k, _)| k.clone()).collect()).unwrap_or_default()
        }
        fn get(&self, area: StorageArea, key: &[u16]) -> Option<Vec<u16>> {
            self.areas.borrow().get(&area).and_then(|a| a.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()))
        }
        fn set(&self, area: StorageArea, key: &[u16], value: &[u16]) -> bool {
            if value.len() > 100 {
                return false;
            }
            let mut areas = self.areas.borrow_mut();
            let list = areas.entry(area).or_default();
            match list.iter_mut().find(|(k, _)| k == key) {
                Some(pair) => pair.1 = value.to_vec(),
                None => list.push((key.to_vec(), value.to_vec())),
            }
            true
        }
        fn remove(&self, area: StorageArea, key: &[u16]) {
            if let Some(list) = self.areas.borrow_mut().get_mut(&area) {
                list.retain(|(k, _)| k != key);
            }
        }
        fn clear(&self, area: StorageArea) {
            self.areas.borrow_mut().remove(&area);
        }
    }

    #[test]
    fn storage_areas_read_write_and_list_their_keys() {
        let mut h = host();
        // No storage for the origin: both attributes throw.
        assert_eq!(eval(&mut h, "var n = []; try { localStorage } catch (e) { n.push(e.name) } try { sessionStorage } catch (e) { n.push(e.name) } n.join(',')"), "SecurityError,SecurityError");
        h.set_storage_access(Rc::new(FakeStorage::default()));
        assert_eq!(
            eval(&mut h, "localStorage.setItem('a', 1); localStorage.b = {toString() { return 'two' }}; localStorage['c d'] = null; \
                          [localStorage.length, localStorage.a, localStorage.getItem('b'), localStorage['c d'], String(localStorage.getItem('zz')), String(localStorage.zz), 'a' in localStorage, 'zz' in localStorage, \
                           Object.keys(localStorage).join(','), localStorage.key(1), String(localStorage.key(9)), JSON.stringify(localStorage), localStorage === localStorage, localStorage instanceof Storage, \
                           sessionStorage.length, sessionStorage !== localStorage, Object.prototype.hasOwnProperty.call(localStorage, 'a')].join('|')"),
            "3|1|two|null|null|undefined|true|false|a,b,c d|b|null|{\\\"a\\\":\\\"1\\\",\\\"b\\\":\\\"two\\\",\\\"c d\\\":\\\"null\\\"}|true|true|0|true|true"
        );
        // Deleting, clearing; a key named like a member is stored but the
        // member still reads; the quota; text that is not well-formed.
        assert_eq!(
            eval(&mut h, "delete localStorage.a; localStorage.removeItem('b'); var after = localStorage.length; localStorage.length = 9; localStorage.setItem('getItem', 'x'); \
                          var odd = '\\ud800x'; sessionStorage.setItem('odd', odd); var quota = ''; try { localStorage.big = 'x'.repeat(200) } catch (e) { quota = e.name } \
                          var r = [after, localStorage.length, localStorage.getItem('length'), typeof localStorage.getItem, localStorage.getItem('getItem'), sessionStorage.getItem('odd') === odd, quota, String(localStorage.big)]; \
                          localStorage.clear(); r.push(localStorage.length, sessionStorage.length); r.join('|')"),
            "1|3|9|function|x|true|QuotaExceededError|undefined|0|1"
        );
        // Another document changed the area: the event.
        h.run_script("var ev = []; window.onstorage = e => ev.push([String(e.key), String(e.oldValue), String(e.newValue), e.url, e.storageArea === localStorage, e instanceof StorageEvent, e.isTrusted].join(' ')); addEventListener('storage', e => ev.push(String(e.key)));");
        let utf16 = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        h.fire_storage_event(StorageArea::Local, Some(&utf16("k")), None, Some(&utf16("v")), "https://example.test/other");
        h.fire_storage_event(StorageArea::Local, None, None, None, "https://example.test/other");
        assert_eq!(eval(&mut h, "ev.join('|')"), "k null v https://example.test/other true true true|k|null null null https://example.test/other true true true|null");
        assert_eq!(eval(&mut h, "var se = new StorageEvent('storage', {key: 'a', newValue: 'b', storageArea: sessionStorage}); [se.key, String(se.oldValue), se.newValue, JSON.stringify(se.url), se.storageArea === sessionStorage].join('|')"), "a|null|b|\\\"\\\"|true");
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// What `Intl` and Annex B give (Boa's `intl_bundled` and `annex-b`).
    const INTL_PROBE: &str = r#"(() => { const r = []; const t = (name, f) => { try { r.push(name + ' = ' + f()); } catch (e) { r.push(name + ' ! ' + e); } };
        t('Intl', () => typeof Intl);
        t('Collator', () => new Intl.Collator('en').compare('a', 'b'));
        t('Collator de sort', () => ['z', 'ä', 'a'].sort(new Intl.Collator('de').compare).join());
        t('DateTimeFormat', () => new Intl.DateTimeFormat('en-US', { year: 'numeric', month: 'long', day: 'numeric', timeZone: 'UTC' }).format(new Date(Date.UTC(2024, 0, 15))));
        t('DateTimeFormat default', () => new Intl.DateTimeFormat('en-US', { timeZone: 'UTC' }).format(new Date(Date.UTC(2024, 0, 15))));
        t('DateTimeFormat time', () => new Intl.DateTimeFormat('en-US', { hour: 'numeric', minute: '2-digit', timeZone: 'UTC' }).format(new Date(Date.UTC(2024, 0, 15, 13, 5))));
        t('DateTimeFormat formatToParts', () => typeof new Intl.DateTimeFormat('en-US').formatToParts);
        t('DateTimeFormat timeZone', () => new Intl.DateTimeFormat().resolvedOptions().timeZone);
        t('NumberFormat', () => new Intl.NumberFormat('en-US').format(1234567.891));
        t('NumberFormat de', () => new Intl.NumberFormat('de-DE').format(1234.5));
        t('NumberFormat currency', () => new Intl.NumberFormat('en-US', { style: 'currency', currency: 'USD' }).format(12.5));
        t('NumberFormat percent', () => new Intl.NumberFormat('en-US', { style: 'percent' }).format(0.25));
        t('NumberFormat compact', () => new Intl.NumberFormat('en-US', { notation: 'compact' }).format(1234567));
        t('PluralRules', () => [new Intl.PluralRules('en').select(1), new Intl.PluralRules('en').select(2), new Intl.PluralRules('en', { type: 'ordinal' }).select(2)].join());
        t('ListFormat', () => new Intl.ListFormat('en').format(['a', 'b', 'c']));
        t('Segmenter', () => [...new Intl.Segmenter('en', { granularity: 'word' }).segment('hi there')].map(s => s.segment).join('|'));
        t('Locale', () => [new Intl.Locale('en-US').language, new Intl.Locale('en-US').region].join());
        t('RelativeTimeFormat', () => new Intl.RelativeTimeFormat('en').format(-1, 'day'));
        t('DisplayNames', () => new Intl.DisplayNames(['en'], { type: 'region' }).of('US'));
        t('DurationFormat', () => typeof Intl.DurationFormat);
        t('getCanonicalLocales', () => Intl.getCanonicalLocales('EN-us').join());
        t('supportedValuesOf', () => typeof Intl.supportedValuesOf);
        t('Number toLocaleString', () => (1234.5).toLocaleString('en-US'));
        t('Date toLocaleDateString', () => new Date(Date.UTC(2024, 0, 15)).toLocaleDateString('en-US', { timeZone: 'UTC' }));
        t('Date toLocaleString', () => new Date(Date.UTC(2024, 0, 15, 13, 5)).toLocaleString('en-US', { timeZone: 'UTC' }));
        t('localeCompare', () => ['a'.localeCompare('b'), 'ä'.localeCompare('z', 'de')].join());
        t('toLocaleUpperCase tr', () => 'i'.toLocaleUpperCase('tr'));
        t('annexB escape', () => escape('a b') + ' ' + unescape('%41'));
        t('annexB __proto__', () => ({ __proto__: Array.prototype }) instanceof Array);
        t('annexB html comment', () => eval('1 <!-- comment\n'));
        t('annexB substr', () => 'abc'.substr(1, 1));
        t('annexB anchor', () => 'x'.anchor('n'));
        t('annexB __defineGetter__', () => typeof ({}).__defineGetter__);
        t('annexB RegExp.$1', () => (/(b)/.test('abc'), RegExp.$1));
        t('annexB compile', () => typeof /x/.compile);
        return r.join('\n'); })()"#;

    #[test]
    fn intl_and_annex_b_work_where_boa_has_them() {
        let mut h = host();
        let out = eval(&mut h, INTL_PROBE).replace("\\n", "\n");
        let lines: Vec<&str> = out.trim_matches('"').lines().collect();
        // What works as in Chrome.
        for want in [
            "Intl = object",
            "Collator = -1",
            "Collator de sort = a,ä,z",
            "DateTimeFormat = January 15, 2024",
            "NumberFormat = 1,234,567.891",
            "NumberFormat de = 1.234,5",
            "NumberFormat compact = 1.2M",
            "PluralRules = one,other,two",
            "ListFormat = a, b, and c",
            "Segmenter = hi| |there",
            "Locale = en,US",
            "getCanonicalLocales = en-US",
            "Number toLocaleString = 1,234.5",
            "localeCompare = -1,-1",
            "toLocaleUpperCase tr = İ",
            "annexB escape = a%20b A",
            "annexB __proto__ = true",
            "annexB html comment = 1",
            "annexB substr = b",
            "annexB __defineGetter__ = function",
            "annexB compile = function",
        ] {
            assert!(lines.contains(&want), "missing {want:?} in {lines:#?}");
        }
        assert!(lines.iter().any(|l| l.starts_with("annexB anchor = <a name=")), "{lines:#?}");
    }

    #[test]
    fn performance_times_marks_measures_and_observes() {
        let mut h = host();
        // now() counts up from the origin, in 100 µs steps; timeOrigin is
        // a wall clock time.
        assert_eq!(
            eval(&mut h, "var a = performance.now(), b = performance.now(); [typeof a, a >= 0, b >= a, Math.abs(a * 10 - Math.round(a * 10)) < 1e-6, performance.timeOrigin > 1.7e12, performance instanceof Performance, Object.prototype.toString.call(performance)].join()"),
            "number,true,true,true,true,true,[object Performance]"
        );
        // Marks: a start given or now, a copied detail; timing names and
        // negative starts throw.
        assert_eq!(
            eval(&mut h, "var d = { k: 1 }; var m = performance.mark('a', { startTime: 5, detail: d }); \
                          [m instanceof PerformanceMark, m instanceof PerformanceEntry, m.name, m.entryType, m.startTime, m.duration, m.detail.k, m.detail !== d, \
                           (() => { try { performance.mark('navigationStart'); return 'no' } catch (e) { return e.name } })(), \
                           (() => { try { performance.mark('x', { startTime: -1 }); return 'no' } catch (e) { return e instanceof TypeError } })(), \
                           new PerformanceMark('loose').name, performance.getEntriesByName('loose').length].join()"),
            "true,true,a,mark,5,0,1,true,SyntaxError,true,loose,0"
        );
        // Measures: between marks, from options, to now; a missing mark throws.
        assert_eq!(
            eval(&mut h, "performance.mark('b', { startTime: 15 }); \
                          var x = performance.measure('ab', 'a', 'b'), y = performance.measure('o', { start: 'a', duration: 7, detail: [1] }), z = performance.measure('z', { end: 20, duration: 4 }); \
                          [x.startTime, x.duration, y.startTime, y.duration, y.detail[0], z.startTime, z.duration, performance.measure('n').startTime, \
                           performance.measure('fromNav', 'navigationStart', 'b').duration + (performance.clearMeasures('fromNav'), 0), \
                           (() => { try { performance.measure('q', 'nope'); return 'no' } catch (e) { return e.name } })(), \
                           (() => { try { performance.measure('q', { start: 1, end: 2, duration: 1 }); return 'no' } catch (e) { return e instanceof TypeError } })()].join()"),
            "5,10,5,7,1,16,4,0,15,SyntaxError,true"
        );
        // The timeline in start order, by type and name; clearing.
        assert_eq!(
            eval(&mut h, "[performance.getEntries().map(e => e.name).join(' '), performance.getEntriesByType('mark').length, performance.getEntriesByName('ab', 'measure').length, \
                           (performance.clearMarks('a'), performance.getEntriesByType('mark').map(e => e.name).join()), (performance.clearMeasures(), performance.getEntriesByType('measure').length), \
                           JSON.stringify(performance.getEntriesByType('mark')[0].toJSON()) === '{\"name\":\"b\",\"entryType\":\"mark\",\"startTime\":15,\"duration\":0,\"detail\":null}'].join('|')"),
            "n a ab o b z|2|1|b|0|true"
        );
        // An observer: called as a task with the new entries; buffered
        // delivers what was there; takeRecords and disconnect.
        h.run_script(
            "var seen = []; var o = new PerformanceObserver((list, obs) => seen.push(list.getEntries().map(e => e.entryType + ':' + e.name).sort().join() + (obs === o))); \
             o.observe({ type: 'mark', buffered: true }); performance.mark('c'); performance.measure('m');",
        );
        h.run_timers(std::time::Instant::now());
        assert_eq!(eval(&mut h, "seen.join('|')"), "mark:b,mark:ctrue");
        assert_eq!(
            eval(&mut h, "[PerformanceObserver.supportedEntryTypes.join(), Object.isFrozen(PerformanceObserver.supportedEntryTypes), \
                           (() => { try { o.observe({}); return 'no' } catch (e) { return e instanceof TypeError } })(), \
                           (performance.mark('d'), o.takeRecords().length), (o.disconnect(), performance.mark('e'), o.takeRecords().length)].join()"),
            "mark,measure,true,true,1,0"
        );
    }

    #[test]
    fn a_logged_error_shows_its_stack() {
        let mut h = host();
        h.run_script("function inner() { return new TypeError('boom') } function outer() { return inner() } console.error(outer()); console.log('plain', 1)");
        let l = lines(&mut h);
        assert_eq!(l.len(), 2, "{l:?}");
        assert!(l[0].starts_with("TypeError: boom"), "{l:?}");
        assert!(l[0].lines().any(|s| s.trim_start().starts_with("at inner")) && l[0].lines().any(|s| s.trim_start().starts_with("at outer")), "{l:?}");
        assert_eq!(l[1], "plain 1");
    }

    #[test]
    fn url_parses_reads_and_sets_its_parts() {
        let mut h = host();
        assert_eq!(
            eval(&mut h, "var u = new URL('https://user:pw@example.com:8080/a/b?x=1&y=2#frag'); \
                          [u.href, u.origin, u.protocol, u.username, u.password, u.host, u.hostname, u.port, u.pathname, u.search, u.hash].join('|')"),
            "https://user:pw@example.com:8080/a/b?x=1&y=2#frag|https://example.com:8080|https:|user|pw|example.com:8080|example.com|8080|/a/b|?x=1&y=2|#frag"
        );
        // A base; invalid input and an invalid base throw TypeErrors.
        assert_eq!(eval(&mut h, "new URL('../c', 'https://example.com/a/b/').href"), "https://example.com/a/c");
        assert_eq!(eval(&mut h, "[() => new URL('nope'), () => new URL('/x', 'bad'), () => URL('https://a/')].map(f => { try { f(); return 'no' } catch (e) { return e instanceof TypeError } }).join()"), "true,true,true");
        assert_eq!(eval(&mut h, "[URL.canParse('https://a'), URL.canParse('a'), URL.canParse('a', 'https://b/'), URL.parse('x'), URL.parse('https://a/').href].join()"), "true,false,true,,https://a/");
        // Setters: what cannot be used is ignored; the default port goes.
        assert_eq!(
            eval(&mut h, "u.pathname = 'c d'; u.port = 'x'; u.hash = ''; u.protocol = 'http'; u.port = '80'; [u.pathname, u.port, u.hash, u.protocol, u.host].join('|')"),
            "/c%20d|||http:|example.com"
        );
        // The search and its params are one: either way, both change.
        assert_eq!(eval(&mut h, "u.search = '?q=a b'; [u.search, u.searchParams.get('q'), u.searchParams === u.searchParams].join('|')"), "?q=a%20b|a b|true");
        assert_eq!(eval(&mut h, "u.searchParams.append('z', '1 2'); u.search"), "?q=a+b&z=1+2");
        assert_eq!(eval(&mut h, "u.searchParams.delete('q'); u.searchParams.delete('z'); [u.search, u.href.includes('?')].join('|')"), "|false");
        assert_eq!(eval(&mut h, "u.href = 'https://other.test/?k=v'; u.searchParams.get('k')"), "v");
        assert_eq!(eval(&mut h, "try { u.href = 'nope'; 'no' } catch (e) { e instanceof TypeError && u.href }"), "https://other.test/?k=v");
        assert_eq!(eval(&mut h, "[JSON.stringify({ u }) === '{\"u\":\"https://other.test/?k=v\"}', String(u)].join()"), "true,https://other.test/?k=v");
    }

    #[test]
    fn url_search_params_build_change_sort_encode_and_iterate() {
        let mut h = host();
        assert_eq!(
            eval(&mut h, "var p = new URLSearchParams('?a=1&b=2&a=3'); [p.getAll('a'), p.size, p.has('a', '3'), p.has('a', '4'), p.get('c')].join('|')"),
            "1,3|3|true|false|"
        );
        assert_eq!(eval(&mut h, "p.delete('a', '1'); p.toString()"), "b=2&a=3");
        assert_eq!(eval(&mut h, "p.append('a', '4'); p.set('a', '9'); p.toString()"), "b=2&a=9");
        // From pairs, from an object; a pair not of two throws.
        assert_eq!(eval(&mut h, "new URLSearchParams([['x', '1'], ['y', 2]]).toString()"), "x=1&y=2");
        assert_eq!(eval(&mut h, "new URLSearchParams({ c: '3', d: '4' }).toString()"), "c=3&d=4");
        assert_eq!(eval(&mut h, "try { new URLSearchParams([['x']]); 'no' } catch (e) { e instanceof TypeError }"), "true");
        assert_eq!(eval(&mut h, "[new URLSearchParams(null).toString(), new URLSearchParams().toString()].join('|')"), "null=|");
        // Sorting is stable, by name.
        assert_eq!(eval(&mut h, "var s = new URLSearchParams('z=b&a=1&z=a&a=0'); s.sort(); s.toString()"), "a=1&a=0&z=b&z=a");
        // The form encoding both ways.
        assert_eq!(eval(&mut h, "new URLSearchParams({ q: 'a b&c=d/é' }).toString()"), "q=a+b%26c%3Dd%2F%C3%A9");
        assert_eq!(eval(&mut h, "new URLSearchParams('q=a+b%20c').get('q')"), "a b c");
        // Iteration, forEach, the iterator's tag; no `new`, a TypeError.
        assert_eq!(
            eval(&mut h, "var i = new URLSearchParams('a=1&b=2'); var seen = []; i.forEach((v, k) => seen.push(k + v)); \
                          [[...i].join(';'), [...i.keys()].join(), [...i.values()].join(), seen.join(), Object.prototype.toString.call(i.entries())].join('|')"),
            "a,1;b,2|a,b|1,2|a1,b2|[object URLSearchParams Iterator]"
        );
        assert_eq!(eval(&mut h, "try { URLSearchParams(); 'no' } catch (e) { e instanceof TypeError }"), "true");
    }

    #[test]
    fn history_and_location_calls_past_the_rate_limit_throw() {
        let mut h = host();
        h.set_history(0, 1, None, false);
        let limit = Rc::new(NavigationRateLimit::default());
        h.set_navigation_rate_limit(limit.clone());
        // 200 calls go through, mixed; the 201st throws and does nothing.
        assert_eq!(
            eval(&mut h, "for (var i = 0; i < 197; i++) history.replaceState(null, '', '/r' + i); history.pushState(null, '', '/p'); location.hash = 'h'; history.back(); \
                          var e; try { history.pushState(null, '', '/q') } catch (x) { e = x } [e.name, e.message, location.pathname].join('|')"),
            "SecurityError|Too many calls to Location or History APIs within a short timeframe.|/p"
        );
        assert_eq!(eval(&mut h, "try { location.reload(); 'no' } catch (x) { x.name }"), "SecurityError");
        assert_eq!(eval(&mut h, "try { history.go(1); 'no' } catch (x) { x.name }"), "SecurityError");
        // The span ends ten seconds after its first call; a new one starts.
        let later = std::time::Instant::now() + NavigationRateLimit::SPAN;
        assert!(limit.allow(later));
        for _ in 1..NavigationRateLimit::COUNT {
            assert!(limit.allow(later));
        }
        assert!(!limit.allow(later), "201st of the new span");
    }

    #[test]
    fn history_pushes_states_and_fires_its_events() {
        let mut h = host();
        h.set_history(0, 1, None, false);
        assert_eq!(eval(&mut h, "[history.length, String(history.state), history.scrollRestoration, history instanceof History, history === history].join('|')"), "1|null|auto|true|true");
        assert_eq!(
            eval(&mut h, "var s = {a: [1, {b: new Date(5)}], m: new Map([[1, new Set([2])]]), n: -0, u: undefined, big: 10n, re: /x/gi, buf: new Uint8Array([1, 2, 3]), err: new RangeError('r'), box: new String('s'), sparse: [1, , 3], '__proto__x': 1}; s.self = s; \
                          history.pushState(s, '', '/next?x#y'); var g = history.state; \
                          [location.href, document.URL, history.length, g !== s, g.self === g, g.a[1].b.getTime(), g.a[1].b instanceof Date, g.m.get(1).has(2), Object.is(g.n, -0), 'u' in g, g.big === 10n, g.re.source + g.re.flags, \
                           g.buf instanceof Uint8Array, g.buf[2], g.err instanceof RangeError, g.err.message, g.box instanceof String, 1 in g.sparse, g.sparse.length, history.state === g].join('|')"),
            "https://example.test/next?x#y|https://example.test/next?x#y|2|true|true|5|true|true|true|true|true|xgi|true|3|true|r|true|false|3|true"
        );
        let requests = h.take_requests();
        assert_eq!(requests.len(), 1);
        let HostRequest::PushState { url: pushed, state, replace } = &requests[0] else { panic!("a push: {requests:?}") };
        assert_eq!((pushed.as_str(), *replace), ("https://example.test/next?x#y", false));
        let pushed_state = state.clone();
        // replaceState keeps the length; what cannot be cloned or belongs
        // to another origin throws and changes nothing.
        assert_eq!(
            eval(&mut h, "history.replaceState('str', '', '?z'); var errs = []; for (var f of [() => history.pushState(() => 1, ''), () => history.pushState({d: document}, ''), () => history.pushState(Symbol(), ''), () => history.pushState(1, '', 'https://other.test/'), () => history.pushState(1, '', 'http://example.test/'), () => history.pushState(1)]) \
                          { try { f(); errs.push('ok') } catch (e) { errs.push(e.name) } } [location.href, history.length, history.state, errs.join(',')].join('|')"),
            "https://example.test/next?z|2|str|DataCloneError,DataCloneError,DataCloneError,SecurityError,SecurityError,TypeError"
        );
        let requests = h.take_requests();
        assert!(matches!(&requests[..], [HostRequest::PushState { replace: true, .. }]), "{requests:?}");
        // Traversals are requests; go(0) reloads; scroll restoration.
        h.run_script("history.back(); history.forward(); history.go(-2); history.go(); history.scrollRestoration = 'manual'; history.scrollRestoration = 'nope';");
        assert_eq!(
            h.take_requests(),
            vec![
                HostRequest::Traverse { delta: -1 },
                HostRequest::Traverse { delta: 1 },
                HostRequest::Traverse { delta: -2 },
                HostRequest::Reload,
                HostRequest::ScrollRestoration { manual: true },
            ]
        );
        assert_eq!(eval(&mut h, "history.scrollRestoration"), "manual");
        // The tab's side: the entry's state, popstate and hashchange.
        h.run_script("var ev = []; onpopstate = e => ev.push('pop ' + JSON.stringify(e.state && e.state.a) + ' ' + (e.state === history.state) + ' ' + (e instanceof PopStateEvent)); onhashchange = e => ev.push('hash ' + e.oldURL + ' ' + e.newURL + ' ' + (e instanceof HashChangeEvent));");
        h.fire_popstate(Some(pushed_state.clone()));
        h.fire_popstate(None);
        h.fire_hashchange(&url("https://example.test/a#1"), &url("https://example.test/a#2"));
        assert_eq!(
            eval(&mut h, "ev.join('|')"),
            "pop [1,{\\\"b\\\":\\\"1970-01-01T00:00:00.005Z\\\"}] true true|pop null true true|hash https://example.test/a#1 https://example.test/a#2 true"
        );
        h.set_history(3, 5, Some(pushed_state), true);
        assert_eq!(eval(&mut h, "[history.length, history.state.a[0], history.scrollRestoration, new PopStateEvent('popstate', {state: 7}).state, new HashChangeEvent('hashchange', {newURL: 'n'}).newURL].join('|')"), "5|1|manual|7|n");
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    #[test]
    fn mutation_observers_get_the_records_of_each_operation() {
        let mut h = host();
        let doc = browser_dom::parse_html(b"<!DOCTYPE html><html><head><title>T</title></head><body><div id=a>old</div><p id=p><b>x</b></p></body></html>");
        h.lend_document(doc, false, Default::default());
        let show = "var show = r => [r.type, r.target.nodeName, [...r.addedNodes].map(n => n.nodeName).join('+'), [...r.removedNodes].map(n => n.nodeName).join('+'), r.previousSibling && r.previousSibling.nodeName, r.nextSibling && r.nextSibling.nodeName, r.attributeName, r.oldValue].join(':');";
        h.run_script(&format!(
            "{show} var calls = []; var mo = new MutationObserver(function (list, o) {{ calls.push(list.map(show).join(' ') + (o === mo && this === mo ? '' : '!')); }}); \
             mo.observe(document.body, {{childList: true, subtree: true, attributes: true, attributeOldValue: true, characterData: true, characterDataOldValue: true}}); \
             var d = document.getElementById('a'); var order = []; Promise.resolve().then(() => order.push('before')); \
             d.setAttribute('x', '1'); d.setAttribute('x', '2'); d.removeAttribute('nope'); d.textContent = 'new'; d.firstChild.data = 'newer'; d.append(document.createElement('i'), 'txt'); \
             Promise.resolve().then(() => order.push('after')); d.classList.add('k'); d.dataset.q = '1'; d.style.color = 'red'; d.id = 'a2';"
        ));
        assert_eq!(
            eval(&mut h, "calls.join(' || ')"),
            "attributes:DIV:::::x: attributes:DIV:::::x:1 childList:DIV:#text:#text:::: characterData:#text::::::new childList:DIV:I+#text::#text::: \
             attributes:DIV:::::class: attributes:DIV:::::data-q: attributes:DIV:::::style: attributes:DIV:::::id:a"
        );
        // The callback is a microtask queued at the first record: after
        // the promise job queued before it, before the one queued after.
        h.run_script("order = []; Promise.resolve().then(() => order.push('p1')); var o2 = new MutationObserver(() => order.push('mo')); o2.observe(d, {attributes: true}); d.title = 't'; d.setAttribute('title', 't'); Promise.resolve().then(() => order.push('p2'));");
        assert_eq!(eval(&mut h, "order.join(',')"), "p1,mo,p2");
        // One record per operation: replaceChild, replaceChildren, insertBefore of a fragment, innerHTML, moves, removal.
        h.run_script(
            "calls = []; var p = document.getElementById('p'); var f = document.createDocumentFragment(); f.append(document.createElement('u'), document.createElement('s')); \
             p.insertBefore(f, p.firstChild); p.replaceChild(document.createElement('em'), p.lastChild); p.replaceChildren(document.createElement('q')); p.innerHTML = '<a></a><b></b>'; \
             d.appendChild(p.firstChild); p.firstChild.replaceWith('t1', document.createElement('hr')); p.before(d.lastChild); p.remove();",
        );
        assert_eq!(
            eval(&mut h, "calls.join(' || ')"),
            "childList:P:U+S:::B:: childList:P:EM:B:S::: childList:P:Q:U+S+EM:::: childList:P:A+B:Q:::: \
             childList:P::A::B:: childList:DIV:A::#text::: childList:P:#text+HR:B:::: childList:DIV::A:#text::: childList:BODY:A::DIV:P:: childList:BODY::P:A:::"
        );
        // A removed subtree is still watched until the callback; takeRecords empties the queue; disconnect stops.
        h.run_script(
            "calls = []; var gone = d; gone.remove(); gone.setAttribute('late', '1'); var taken = mo.takeRecords().map(show).join(' '); gone.setAttribute('later', '1'); \
             var filtered = []; var fo = new MutationObserver(l => filtered.push(l.map(show).join(' '))); fo.observe(document.documentElement, {attributeFilter: ['lang'], subtree: true}); \
             document.body.setAttribute('lang', 'en'); document.body.setAttribute('dir', 'ltr'); document.title = 'New title';",
        );
        assert_eq!(eval(&mut h, "taken"), "childList:BODY::DIV::A:: attributes:DIV:::::late:");
        assert_eq!(eval(&mut h, "calls.join(' || ')"), "attributes:DIV:::::later: attributes:BODY:::::lang: attributes:BODY:::::dir:");
        assert_eq!(eval(&mut h, "filtered.join(' || ')"), "attributes:BODY:::::lang:");
        h.run_script("calls = []; filtered = []; gone.setAttribute('after', '1'); mo.disconnect(); fo.disconnect(); document.body.setAttribute('z', '1'); var titles = []; new MutationObserver(l => titles.push(l.map(show).join(' '))).observe(document.head, {childList: true, subtree: true}); document.title = 'Again';");
        assert_eq!(eval(&mut h, "calls.length + '|' + filtered.length + '|' + titles.join(' ')"), "0|0|childList:TITLE:#text:#text::::");
        // Bad options and targets.
        assert_eq!(
            eval(&mut h, "var errs = []; var m = new MutationObserver(() => {}); for (var f of [() => m.observe(document.body, {}), () => m.observe(document.body), () => m.observe({}, {childList: true}), () => m.observe(document.body, {attributes: false, attributeOldValue: true}), \
                          () => m.observe(document.body, {characterData: false, characterDataOldValue: true}), () => m.observe(document.body, {attributes: false, attributeFilter: ['a']}), () => new MutationObserver(1), () => MutationObserver(() => {})]) \
                          { try { f(); errs.push('ok') } catch (e) { errs.push(e.name) } } [errs.join(','), typeof WebKitMutationObserver, m.takeRecords().length].join('|')"),
            "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError|function|0"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// Which of the web platform's commonly used globals and members the
    /// engine does not have: `cargo test -p browser-script
    /// probe_missing_apis -- --ignored --nocapture`. A list to work from,
    /// not a test of anything.
    #[test]
    #[ignore]
    fn probe_missing_apis() {
        let mut h = host();
        h.lend_document(browser_dom::parse_html(b"<!DOCTYPE html><body><div id=d></div><form id=f><input id=i></form></body>"), false, Default::default());
        let globals = "NodeFilter MessageChannel MessagePort BroadcastChannel Worker SharedWorker AbortController AbortSignal Blob File FileReader FileList FormData \
            Headers Request Response ReadableStream WritableStream TransformStream TextEncoder TextDecoder URL URLSearchParams WebSocket EventSource XMLHttpRequest \
            DOMParser XMLSerializer Range Selection TreeWalker NodeIterator DOMException Event CustomEvent EventTarget UIEvent MouseEvent KeyboardEvent PointerEvent \
            TouchEvent FocusEvent InputEvent WheelEvent ErrorEvent PromiseRejectionEvent MessageEvent AnimationEvent TransitionEvent CompositionEvent ClipboardEvent \
            DragEvent HashChangeEvent PopStateEvent PageTransitionEvent BeforeUnloadEvent StorageEvent ProgressEvent CloseEvent SubmitEvent FormDataEvent ToggleEvent \
            ResizeObserver ResizeObserverEntry IntersectionObserver IntersectionObserverEntry MutationObserver MutationRecord PerformanceObserver \
            requestAnimationFrame cancelAnimationFrame requestIdleCallback cancelIdleCallback queueMicrotask structuredClone setTimeout setInterval clearTimeout \
            clearInterval fetch atob btoa matchMedia getComputedStyle getSelection scrollTo scrollBy scroll open close stop postMessage addEventListener \
            removeEventListener dispatchEvent alert confirm prompt print focus blur reportError createImageBitmap localStorage sessionStorage indexedDB caches \
            cookieStore navigator location history screen performance crypto customElements visualViewport devicePixelRatio innerWidth innerHeight outerWidth \
            outerHeight scrollX scrollY pageXOffset pageYOffset screenX screenY screenLeft screenTop origin isSecureContext crossOriginIsolated name frames length \
            parent top opener frameElement self window document closed status event onload onerror onunhandledrejection onmessage onresize onscroll onpopstate \
            onhashchange onbeforeunload onpagehide onpageshow onstorage Image Audio Option HTMLDocument Document DocumentFragment DocumentType ShadowRoot Element \
            HTMLElement SVGElement SVGSVGElement MathMLElement Node Text Comment CDATASection ProcessingInstruction CharacterData NodeList HTMLCollection \
            HTMLFormControlsCollection HTMLOptionsCollection RadioNodeList DOMTokenList DOMStringMap NamedNodeMap Attr DOMRect DOMRectReadOnly DOMRectList DOMPoint \
            DOMPointReadOnly DOMMatrix DOMMatrixReadOnly DOMQuad DOMImplementation CSSStyleSheet CSSStyleDeclaration CSSRule CSSStyleRule CSSMediaRule CSSRuleList \
            StyleSheet StyleSheetList MediaList MediaQueryList MediaQueryListEvent CSS Intl WebAssembly WeakRef FinalizationRegistry console Notification Storage \
            Navigator Location History Window Screen Performance PerformanceEntry PerformanceMark PerformanceMeasure PerformanceResourceTiming \
            PerformanceNavigationTiming CanvasRenderingContext2D OffscreenCanvas ImageData ImageBitmap Path2D FontFace FontFaceSet TextMetrics DataTransfer \
            MediaSource AudioContext Animation KeyframeEffect DocumentTimeline trustedTypes scheduler navigation CompressionStream DecompressionStream \
            TextEncoderStream TextDecoderStream CountQueuingStrategy ByteLengthQueuingStrategy XPathResult XPathEvaluator XPathExpression CustomElementRegistry \
            ElementInternals URLPattern Crypto SubtleCrypto CryptoKey ValidityState VisualViewport ScreenOrientation IdleDeadline StaticRange AbstractRange \
            HTMLSlotElement HTMLTemplateElement HTMLCanvasElement HTMLVideoElement HTMLIFrameElement Iterator SharedArrayBuffer Atomics AggregateError";
        let members = "document:createRange createTreeWalker createNodeIterator createEvent createDocumentFragment createComment createTextNode createElementNS \
            createCDATASection createProcessingInstruction importNode adoptNode getElementById getElementsByName getElementsByClassName getElementsByTagName \
            getElementsByTagNameNS querySelector querySelectorAll elementFromPoint elementsFromPoint caretRangeFromPoint caretPositionFromPoint hasFocus write writeln \
            open close execCommand queryCommandSupported getSelection implementation defaultView activeElement currentScript scripts links images forms embeds \
            plugins anchors styleSheets adoptedStyleSheets cookie referrer URL documentURI baseURI domain characterSet charset inputEncoding contentType compatMode \
            visibilityState hidden readyState fonts scrollingElement fullscreenElement fullscreenEnabled pictureInPictureElement pointerLockElement doctype \
            lastModified dir designMode title head body documentElement childElementCount children firstElementChild lastElementChild append prepend \
            replaceChildren startViewTransition timeline getAnimations exitFullscreen exitPointerLock all location onreadystatechange onvisibilitychange \
            hasStorageAccess requestStorageAccess featurePolicy rootElement prerendering wasDiscarded\n\
            d:attachShadow shadowRoot slot assignedSlot getAttribute getAttributeNS setAttribute setAttributeNS removeAttribute removeAttributeNS hasAttribute \
            hasAttributeNS hasAttributes getAttributeNames toggleAttribute getAttributeNode attributes closest matches webkitMatchesSelector insertAdjacentHTML \
            insertAdjacentElement insertAdjacentText outerHTML innerHTML getBoundingClientRect getClientRects scrollIntoView scrollIntoViewIfNeeded scrollTo scrollBy \
            scroll scrollTop scrollLeft scrollWidth scrollHeight clientWidth clientHeight clientTop clientLeft animate getAnimations requestFullscreen \
            requestPointerLock setPointerCapture releasePointerCapture hasPointerCapture checkVisibility computedStyleMap part role ariaLabel ariaHidden id className \
            classList tagName localName namespaceURI prefix children childElementCount firstElementChild lastElementChild previousElementSibling nextElementSibling \
            before after replaceWith remove append prepend replaceChildren setHTMLUnsafe getHTML moveBefore getElementsByTagName getElementsByClassName \
            querySelector querySelectorAll style dataset hidden title lang dir tabIndex accessKey draggable contentEditable isContentEditable inert innerText \
            outerText offsetParent offsetTop offsetLeft offsetWidth offsetHeight click focus blur attachInternals popover showPopover hidePopover togglePopover \
            nonce autofocus spellcheck translate enterKeyHint inputMode onclick onload onerror oninput onchange onkeydown onfocus onblur onscroll onanimationend \
            ontransitionend nodeType nodeName baseURI isConnected ownerDocument parentNode parentElement childNodes firstChild lastChild previousSibling \
            nextSibling nodeValue textContent hasChildNodes getRootNode normalize cloneNode isEqualNode isSameNode compareDocumentPosition contains lookupPrefix \
            lookupNamespaceURI isDefaultNamespace insertBefore appendChild replaceChild removeChild addEventListener removeEventListener dispatchEvent align\n\
            new Event('x'):composedPath stopPropagation stopImmediatePropagation preventDefault initEvent target srcElement currentTarget eventPhase bubbles \
            cancelable defaultPrevented composed isTrusted timeStamp returnValue cancelBubble type NONE CAPTURING_PHASE AT_TARGET BUBBLING_PHASE\n\
            navigator:userAgent userAgentData appVersion appName product productSub vendor vendorSub language languages platform onLine cookieEnabled \
            hardwareConcurrency deviceMemory maxTouchPoints sendBeacon clipboard serviceWorker permissions mediaDevices geolocation connection storage locks share \
            canShare vibrate webdriver plugins mimeTypes doNotTrack javaEnabled pdfViewerEnabled getBattery credentials mediaSession wakeLock scheduling \
            globalPrivacyControl userActivation getGamepads requestMediaKeySystemAccess registerProtocolHandler\n\
            screen:width height availWidth availHeight availLeft availTop colorDepth pixelDepth orientation\n\
            history:length state scrollRestoration pushState replaceState back forward go\n\
            location:href protocol host hostname port pathname search hash origin assign replace reload ancestorOrigins toString\n\
            performance:now timeOrigin mark measure getEntries getEntriesByType getEntriesByName clearMarks clearMeasures timing navigation memory \
            setResourceTimingBufferSize clearResourceTimings toJSON eventCounts addEventListener\n\
            console:log info warn error debug trace table group groupCollapsed groupEnd time timeEnd timeLog count countReset assert dir dirxml clear\n\
            document.getElementById('i'):value defaultValue type name checked defaultChecked disabled readOnly required placeholder form labels validity \
            validationMessage willValidate checkValidity reportValidity setCustomValidity select setSelectionRange selectionStart selectionEnd selectionDirection \
            setRangeText maxLength minLength min max step pattern multiple accept autocomplete files list stepUp stepDown valueAsNumber valueAsDate size src alt \
            width height indeterminate showPicker\n\
            document.getElementById('f'):action method enctype encoding target noValidate acceptCharset autocomplete elements length name submit requestSubmit \
            reset checkValidity reportValidity rel relList\n\
            document.createElement('a'):href protocol host hostname port pathname search hash origin username password target rel relList download ping \
            hreflang type text referrerPolicy\n\
            document.createElement('img'):src srcset sizes alt width height naturalWidth naturalHeight complete currentSrc decode loading decoding crossOrigin \
            referrerPolicy useMap isMap fetchPriority x y\n\
            document.createElement('script'):src type async defer noModule crossOrigin integrity text charset event htmlFor referrerPolicy nonce fetchPriority \
            blocking\n\
            document.createElement('link'):href rel relList as media type sizes crossOrigin integrity hreflang disabled sheet referrerPolicy fetchPriority \
            imageSrcset imageSizes blocking\n\
            document.createElement('style'):sheet media disabled type blocking\n\
            document.createElement('template'):content shadowRootMode\n\
            document.createElement('iframe'):src srcdoc name sandbox allow allowFullscreen contentWindow contentDocument loading referrerPolicy width height\n\
            document.createElement('canvas'):getContext toDataURL toBlob width height transferControlToOffscreen captureStream\n\
            document.createElement('video'):src currentSrc play pause load canPlayType currentTime duration paused ended muted volume playbackRate readyState \
            networkState autoplay loop controls preload poster videoWidth videoHeight buffered played seekable error textTracks addTextTrack\n\
            document.createElement('select'):value selectedIndex options length form selectedOptions add remove item namedItem multiple size disabled required \
            name type labels validity\n\
            document.createElement('textarea'):value defaultValue form select setSelectionRange selectionStart selectionEnd rows cols wrap maxLength placeholder \
            readOnly disabled required name textLength labels validity\n\
            document.createElement('button'):type form name value disabled formAction formMethod labels validity popoverTargetElement command commandForElement\n\
            document.createElement('label'):htmlFor control form\n\
            document.createElement('dialog'):open returnValue show showModal close requestClose\n\
            document.createElement('details'):open name\n\
            document.createElement('table'):rows tBodies tHead tFoot caption insertRow deleteRow createTHead createTBody createCaption\n\
            document.createElement('div').style:cssText length getPropertyValue setProperty removeProperty getPropertyPriority item parentRule color cssFloat\n\
            document.createElement('div').classList:add remove toggle contains replace item length value supports entries forEach keys values\n\
            document.createTextNode('x'):data length wholeText splitText substringData appendData insertData deleteData replaceData before after replaceWith \
            remove assignedSlot nextElementSibling previousElementSibling\n\
            document.createDocumentFragment():children childElementCount firstElementChild lastElementChild append prepend replaceChildren querySelector \
            querySelectorAll getElementById\n\
            new XMLHttpRequest():open send abort setRequestHeader getResponseHeader getAllResponseHeaders overrideMimeType readyState status statusText response \
            responseText responseType responseURL responseXML timeout withCredentials upload onreadystatechange onload onerror\n\
            new Response(''):ok status statusText headers url type redirected body bodyUsed clone text json arrayBuffer blob formData bytes\n\
            new Request('https://example.test/'):url method headers body bodyUsed mode credentials cache redirect referrer referrerPolicy integrity keepalive \
            signal clone text json arrayBuffer blob formData duplex\n\
            Promise:all allSettled any race resolve reject withResolvers try\n\
            Object:hasOwn fromEntries groupBy entries values assign\n\
            Array:from of isArray fromAsync\n\
            []:at flat flatMap findLast findLastIndex toSorted toReversed toSpliced with includes copyWithin\n\
            '':replaceAll at matchAll padStart padEnd trimStart trimEnd isWellFormed toWellFormed normalize localeCompare\n\
            new Set():union intersection difference isSubsetOf\n\
            new Map():entries forEach\n\
            Map:groupBy\n\
            Error:captureStackTrace stackTraceLimit\n\
            Symbol:asyncIterator dispose asyncDispose\n\
            Math:sumPrecise clz32 fround hypot\n\
            JSON:rawJSON parse stringify\n\
            Intl:Collator DateTimeFormat NumberFormat PluralRules ListFormat Segmenter Locale RelativeTimeFormat DisplayNames DurationFormat getCanonicalLocales \
            supportedValuesOf";
        let code = format!(
            "var missing = []; for (var g of {globals:?}.split(/\\s+/)) if (g && !(g in window)) missing.push(g); \
             var out = ['GLOBALS: ' + missing.join(' ')]; \
             for (var line of {members:?}.split('\\n')) {{ var at = line.indexOf(':'), expr = line.slice(0, at).trim(), names = line.slice(at + 1).trim().split(/\\s+/); \
               var lacking; try {{ var o = eval('(' + expr + ')'); lacking = names.filter(n => n && !(n in Object(o))); }} catch (e) {{ lacking = ['<' + e + '>']; }} \
               if (lacking.length) out.push(expr + ': ' + lacking.join(' ')); }} out.join('\\n')"
        );
        match h.eval_to_string(&code) {
            Ok(text) => println!("{}", text.trim_matches('"').replace("\\n", "\n")),
            Err(err) => println!("the probe failed: {err}"),
        }
    }

    /// Documents other than the page's: `document.implementation`,
    /// `importNode`, `adoptNode`, `doctype`, `DOMParser`.
    #[test]
    fn other_documents() {
        let mut h = host();
        h.lend_document(browser_dom::parse_html(b"<!DOCTYPE html><head><title>Page</title></head><body><p id=p>one</p></body>"), false, Default::default());
        // createHTMLDocument: the tree, the interfaces, its own state.
        assert_eq!(
            eval(&mut h, "var d = document.implementation.createHTMLDocument('T'); [d instanceof HTMLDocument, d instanceof Document, d !== document, d.nodeType, \
                          d.doctype.name, d.documentElement.outerHTML, d.title, d.URL, d.readyState, d.compatMode, d.contentType, d.location, d.defaultView, d.cookie, \
                          d.body.ownerDocument === d, d.ownerDocument, d.body.isConnected, document.implementation === document.implementation, \
                          d.implementation !== document.implementation, document.implementation instanceof DOMImplementation, document.implementation.hasFeature()].join('|')"),
            "true|true|true|9|html|<html><head><title>T</title></head><body></body></html>|T|about:blank|complete|CSS1Compat|text/html|||\
             |true||true|true|true|true|true"
        );
        assert_eq!(eval(&mut h, "document.implementation.createHTMLDocument().head.childNodes.length + '|' + document.doctype.name"), "0|html");
        // What jQuery asks at start, and its parseHTML: nothing of the
        // page changes.
        assert_eq!(
            eval(&mut h, "var b = document.implementation.createHTMLDocument('').body; b.innerHTML = '<form></form><form></form>'; var n = b.childNodes.length; \
                          var c = document.implementation.createHTMLDocument(''); var base = c.createElement('base'); base.href = 'https://other.test/x/'; c.head.appendChild(base); \
                          var e = c.createElement('DIV'); e.innerHTML = '<img src=a.png><script>window.ran = 1</' + 'script><i>t</i>'; c.body.appendChild(e); \
                          [n, e.tagName, e.ownerDocument === c, e.firstChild.ownerDocument === c, c.querySelectorAll('i').length, c.getElementById('p'), typeof window.ran, \
                           c.baseURI, (e.innerHTML += '<a href=y></a>', e.lastChild.href), base.href, c.title = 'New', c.title, document.head.textContent, c.createTextNode('x').ownerDocument === c, \
                           c.createDocumentFragment().ownerDocument === c, c.createComment('x').ownerDocument === c].join('|')"),
            "2|DIV|true|true|1||undefined|https://other.test/x/|https://other.test/x/y|https://other.test/x/|New|New|Page|true|true|true"
        );
        // Insertion adopts; adoptNode and importNode.
        assert_eq!(
            eval(&mut h, "var i = e.lastChild; document.body.appendChild(i); var a = [i.ownerDocument === document, i.parentNode === document.body, e.childNodes.length]; \
                          var p = document.getElementById('p'); var copy = c.importNode(p, true); a.push(copy !== p, copy.ownerDocument === c, copy.textContent, copy.parentNode, p.ownerDocument === document); \
                          var shallow = document.importNode(e); a.push(shallow.ownerDocument === document, shallow.childNodes.length); \
                          var back = c.adoptNode(p); a.push(back === p, p.parentNode, p.ownerDocument === c, document.getElementById('p')); \
                          document.adoptNode(p); a.push(p.ownerDocument === document); \
                          for (var f of [() => document.importNode(c), () => document.adoptNode(c), () => document.importNode(1)]) { try { f(); a.push('ok') } catch (x) { a.push(x.name) } } a.join('|')"),
            "true|true|3|true|true|one||true|true|0|true||true||true|NotSupportedError|NotSupportedError|TypeError"
        );
        // createDocument and createDocumentType.
        assert_eq!(
            eval(&mut h, "var t = document.implementation.createDocumentType('svg', 'pub', 'sys'); var x = document.implementation.createDocument('http://www.w3.org/2000/svg', 'svg', t); \
                          var el = x.createElement('Foo'); var r = [x instanceof XMLDocument, x instanceof Document, x instanceof HTMLDocument, x.contentType, x.documentElement.namespaceURI, \
                          x.documentElement.tagName, x.doctype === t, t.ownerDocument === x, t.publicId, el.tagName, el.namespaceURI, x.body, \
                          document.implementation.createDocument(null, '', null).childNodes.length, document.implementation.createDocument('http://www.w3.org/1999/xhtml', 'html', null).createElement('P').namespaceURI]; \
                          for (var f of [() => document.implementation.createDocument(null, 'a:b', null), () => document.implementation.createDocument('x', '1a', null), \
                                         () => document.implementation.createDocumentType('a b', '', ''), () => document.implementation.createDocument('x', 'y', {})]) \
                          { try { f(); r.push('ok') } catch (x) { r.push(x.name) } } r.join('|')"),
            "true|true|false|image/svg+xml|http://www.w3.org/2000/svg|svg|true|true|pub|Foo||\
             |0|http://www.w3.org/1999/xhtml|NamespaceError|InvalidCharacterError|InvalidCharacterError|TypeError"
        );
        // DOMParser.
        assert_eq!(
            eval(&mut h, "var dp = new DOMParser(); var hd = dp.parseFromString('<title>x</title><p class=a>hi<noscript><b>n</b></noscript><script>window.ran2 = 1</' + 'script>', 'text/html'); \
                          var xd = dp.parseFromString('<a xmlns:k=\"urn:k\"><k:b k:c=\"1\">t</k:b><!--c--><?pi d?></a>', 'application/xml'); \
                          var bad = dp.parseFromString('<a><b></a>', 'text/xml'); var r = [dp instanceof DOMParser, hd instanceof HTMLDocument, hd.title, hd.body.firstChild.className, \
                          hd.querySelector('noscript b') !== null, typeof window.ran2, hd.URL === document.URL, hd.contentType, xd instanceof XMLDocument, xd.contentType, xd.documentElement.tagName, \
                          xd.documentElement.firstChild.tagName, xd.documentElement.firstChild.namespaceURI, xd.documentElement.firstChild.localName, \
                          xd.documentElement.firstChild.getAttributeNS('urn:k', 'c'), xd.documentElement.childNodes.length, xd.documentElement.lastChild.nodeType, \
                          Array.from(xd.documentElement.attributes).map(a => a.name + '=' + a.value + '=' + a.namespaceURI).join(','), bad.documentElement.localName, bad.getElementsByTagName('parsererror').length]; \
                          for (var f of [() => dp.parseFromString('x', 'text/plain'), () => dp.parseFromString('x'), () => DOMParser()]) { try { f(); r.push('ok') } catch (x) { r.push(x.name) } } r.join('|')"),
            "true|true|x|a|true|undefined|true|text/html|true|application/xml|a|k:b|urn:k|b|1|3|7|xmlns:k=urn:k=http://www.w3.org/2000/xmlns/|parsererror|1|TypeError|TypeError|TypeError"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// `platform.rs`: character data editing, `ProcessingInstruction` and
    /// `CDATASection`, the document's element lists, visibility,
    /// `performance.timing`.
    #[test]
    fn platform_members() {
        let mut h = host();
        h.lend_document(
            browser_dom::parse_html(b"<!DOCTYPE html><body><p id=p>hello world</p><img><a href=x></a><a name=n></a><area href=y><embed><script></script></body>"),
            false,
            Default::default(),
        );
        assert_eq!(
            eval(&mut h, "var t = document.getElementById('p').firstChild; var r = [t.substringData(6, 100), t.substringData(0, 5)]; t.appendData('!'); t.insertData(0, '>'); t.deleteData(1, 6); \
                          t.replaceData(0, 1, 'W'); r.push(t.data); var rest = t.splitText(3); r.push(t.data, rest.data, rest.previousSibling === t, t.wholeText, rest.wholeText, t.parentNode.childNodes.length); \
                          var lone = document.createTextNode('abc'); var half = lone.splitText(1); r.push(lone.data, half.data, half.parentNode); \
                          for (var f of [() => t.substringData(99, 1), () => t.deleteData(99, 1), () => t.splitText(99), () => t.substringData(1), () => Text.prototype.splitText.call(document.body, 1)]) \
                          { try { f(); r.push('ok') } catch (x) { r.push(x.name) } } r.join('|')"),
            "world|hello|Wworld!|Wwo|rld!|true|Wworld!|Wworld!|2|a|bc||IndexSizeError|IndexSizeError|IndexSizeError|TypeError|TypeError"
        );
        assert_eq!(
            eval(&mut h, "var x = document.implementation.createDocument(null, 'r', null); var pi = x.createProcessingInstruction('xml-stylesheet', 'href=a'); var cd = x.createCDATASection('<raw>'); \
                          x.documentElement.append(pi, cd); var r = [pi instanceof ProcessingInstruction, pi instanceof CharacterData, pi.nodeType, pi.nodeName, pi.target, pi.data, pi.ownerDocument === x, \
                          cd instanceof CDATASection, cd instanceof Text, cd.nodeType, cd.nodeName, cd.data, cd.cloneNode().nodeType, document.createProcessingInstruction('a', 'b').target, typeof CDATASection]; \
                          for (var f of [() => document.createCDATASection('x'), () => x.createCDATASection(']]>'), () => x.createProcessingInstruction('1a', ''), () => x.createProcessingInstruction('a', '?>'), () => x.createProcessingInstruction('a')]) \
                          { try { f(); r.push('ok') } catch (e) { r.push(e.name) } } r.join('|')"),
            "true|true|7|xml-stylesheet|xml-stylesheet|href=a|true|true|true|4|#cdata-section|<raw>|4|a|function|NotSupportedError|InvalidCharacterError|InvalidCharacterError|InvalidCharacterError|TypeError"
        );
        assert_eq!(
            eval(&mut h, "var before = [document.images.length, document.embeds.length, document.plugins.length, document.links.length, document.scripts.length, document.anchors.length]; \
                          document.body.appendChild(document.createElement('img')); [before.join(), document.images.length, document.images === document.images, document.images instanceof HTMLCollection, \
                          document.links[1].tagName, document.implementation.createHTMLDocument('').images.length, document.visibilityState, document.hidden, \
                          document.implementation.createHTMLDocument('').visibilityState, typeof performance.timing.navigationStart, performance.timing.navigationStart === Math.round(performance.timeOrigin), \
                          performance.timing.loadEventEnd, performance.timing instanceof PerformanceTiming, performance.timing === performance.timing, performance.navigation.type, \
                          performance.navigation.redirectCount, PerformanceNavigation.TYPE_RELOAD, Object.keys(performance.timing.toJSON()).length].join('|')"),
            "1,1,1,2,1,1|2|true|true|AREA|0|visible|false|hidden|number|true|0|true|true|0|0|1|21"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// A class's `toString` says `class` (the engine has no source text
    /// for one); functions keep their text, natives say native code.
    #[test]
    fn class_to_string_says_class() {
        let mut h = host();
        h.lend_document(browser_dom::parse_html(b"<!DOCTYPE html><body></body>"), false, Default::default());
        assert_eq!(
            eval(&mut h, "[(class{}).toString(), (function f(a){return a}).toString(), (a=>a+1).toString(), document.createElement.toString(), Math.max.toString(), \
                          (class A extends Object{ m(){} }).toString(), /\\bclass\\b/.test(class{}.toString()), Function.prototype.toString.toString(), String(class B {})].join(' ## ')"),
            "class { } ## function f(a){return a} ## a=>a+1 ## function createElement() { [native code] } ## function max() { [native code] } ## class A { } ## true ## \
             function toString() { [native code] } ## class B { }"
        );
    }

    /// Media elements with no decoder: every member, nothing playable.
    #[test]
    fn media_elements_without_decoders() {
        let mut h = host();
        h.lend_document(browser_dom::parse_html(b"<!DOCTYPE html><body><video id=v width=320 muted loop></video></body>"), false, Default::default());
        assert_eq!(
            eval(&mut h, "var a = new Audio(), v = document.getElementById('v'); var p = a.play(); p.catch(function(){}); a.pause(); a.load(); \
                          [typeof a.load, a.canPlayType('video/mp4'), a.paused, a.readyState, a.networkState, a.error, isNaN(a.duration), a.currentTime, a.volume, a.buffered.length, \
                           a.buffered instanceof TimeRanges, p instanceof Promise, v.width, v.height, v.videoWidth, v.muted, v.loop, v.autoplay, v.preload, v.src, v.currentSrc, \
                           HTMLMediaElement.HAVE_ENOUGH_DATA, v.NETWORK_NO_SOURCE, MediaError.MEDIA_ERR_SRC_NOT_SUPPORTED, v.textTracks.length, v.addTextTrack('captions', 'x').kind, \
                           v.textTracks.length, a.playbackRate, a.defaultMuted].join(' ')"),
            "function maybe true 0 3  true 0 1 0 true true 320 0 0 true true false metadata   4 3 4 0 captions 1 1 false"
        );
        assert!(lines(&mut h).is_empty());
    }

    /// Media Source Extensions: a `<video>` attached to a `MediaSource`
    /// by an object URL, fed an initialization segment and media
    /// segments; the ready states, the events, seeking, the clock, the
    /// end of the stream, removal and the errors.
    #[test]
    fn media_source_feeds_a_video_element() {
        use browser_media::mp4::testing::{init_segment, media_segment};
        let js = |bytes: Vec<u8>| format!("new Uint8Array([{}])", bytes.iter().map(u8::to_string).collect::<Vec<_>>().join(","));
        let second = |start: u64| js(media_segment(1, start, &(0..25).map(|i| (40, 0, i == 0)).collect::<Vec<_>>()));
        let mut h = host();
        h.lend_document(browser_dom::parse_html(b"<!DOCTYPE html><body><video id=v></video></body>"), false, Default::default());
        let spin = |h: &mut ScriptHost| {
            for _ in 0..12 {
                h.run_timers(Instant::now() + std::time::Duration::from_millis(2));
            }
        };
        assert_eq!(
            eval(&mut h, "var v = document.getElementById('v'), ms = new MediaSource(), log = [], t = function (f) { try { f(); return 'no'; } catch (e) { return e.name; } }; \
                          ['sourceopen', 'sourceended', 'sourceclose'].forEach(function (n) { ms.addEventListener(n, function () { log.push(n); }); }); \
                          ['loadstart', 'durationchange', 'loadedmetadata', 'resize', 'loadeddata', 'canplay', 'canplaythrough', 'play', 'playing', 'waiting', 'seeking', 'seeked', 'ended', 'pause', 'error', 'emptied'] \
                              .forEach(function (n) { v.addEventListener(n, function () { log.push(n); }); }); \
                          var url = URL.createObjectURL(ms); v.src = url; \
                          [ms.readyState, isNaN(ms.duration), ms instanceof EventTarget, MediaSource.isTypeSupported('video/mp4; codecs=\"avc1.640028\"'), MediaSource.isTypeSupported('video/webm'), \
                           MediaSource.isTypeSupported(''), url.indexOf('blob:') === 0, v.canPlayType('video/mp4; codecs=\"avc1.640028\"'), v.canPlayType('video/ogg'), \
                           t(function () { ms.addSourceBuffer('video/mp4'); }), ms.sourceBuffers instanceof SourceBufferList, ms.sourceBuffers.length].join(' ')"),
            "closed true true true false false true probably  InvalidStateError true 0"
        );
        spin(&mut h);
        assert_eq!(eval(&mut h, "[ms.readyState, v.networkState, v.readyState, v.currentSrc === url, log.join(',')].join(' ')"), "open 2 0 true loadstart,sourceopen");
        // The initialization segment: metadata.
        assert_eq!(
            eval(&mut h, &format!(
                "log = []; var sb = ms.addSourceBuffer('video/mp4; codecs=\"avc1.640028\"'); \
                 ['updatestart', 'update', 'updateend', 'error', 'abort'].forEach(function (n) {{ sb.addEventListener(n, function () {{ log.push(n); }}); }}); \
                 sb.onupdateend = function () {{ log.push('on'); }}; \
                 sb.appendBuffer({}); \
                 [sb.updating, sb.mode, sb.timestampOffset, sb.appendWindowStart, sb.appendWindowEnd, ms.sourceBuffers.length, ms.sourceBuffers[0] === sb, ms.activeSourceBuffers.length, \
                  t(function () {{ sb.appendBuffer(new Uint8Array(1)); }}), t(function () {{ ms.addSourceBuffer('video/webm'); }}), t(function () {{ ms.addSourceBuffer(''); }}), \
                  t(function () {{ sb.appendBuffer(1); }}), t(function () {{ ms.duration = 5; }})].join(' ')",
                js(init_segment(&[(1, true, 1000)], 0))
            )),
            "true segments 0 0 Infinity 1 true 0 InvalidStateError NotSupportedError TypeError TypeError InvalidStateError"
        );
        spin(&mut h);
        assert_eq!(
            eval(&mut h, "[sb.updating, ms.activeSourceBuffers[0] === sb, v.readyState, v.videoWidth, v.videoHeight, v.duration, ms.duration, v.buffered.length, v.seekable.length, log.join(',')].join(' ')"),
            "false true 1 640 360 Infinity Infinity 0 0 updatestart,durationchange,loadedmetadata,resize,update,updateend,on"
        );
        // The tab is told the natural size, for the element's box.
        let updates = h.take_video_updates();
        assert!(updates.iter().any(|u| matches!(u, VideoUpdate::Size(_, 640, 360))), "{updates:?}");
        // One second of frames: data at the position, some of it ahead.
        eval(&mut h, &format!("log = []; sb.appendBuffer({});", second(0)));
        spin(&mut h);
        assert_eq!(
            eval(&mut h, "[v.readyState, v.buffered.length, v.buffered.start(0), v.buffered.end(0), sb.buffered.end(0), v.seekable.end(0), v.paused, t(function () { v.buffered.end(1); }), log.join(',')].join(' ')"),
            "3 1 0 1 1 1 true IndexSizeError updatestart,update,updateend,on,loadeddata,canplay"
        );
        // Three more: enough to play through.
        for start in [1000, 2000, 3000] {
            eval(&mut h, &format!("sb.appendBuffer({});", second(start)));
            spin(&mut h);
        }
        assert_eq!(eval(&mut h, "[v.readyState, v.buffered.end(0), log.indexOf('canplaythrough') > 0].join(' ')"), "4 4 true");
        // These frames hold no picture: once the decoder has been through
        // them none is coming, and a paused element asks for no frames.
        let waited = Instant::now();
        while h.has_frame_callbacks() && waited.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!h.has_frame_callbacks(), "nothing to draw, no frames asked for");
        // Playing: the clock moves the position; pausing holds it.
        eval(&mut h, "log = []; var played = 'no'; v.play().then(function () { played = 'yes'; });");
        spin(&mut h);
        std::thread::sleep(std::time::Duration::from_millis(40));
        assert_eq!(eval(&mut h, "[v.paused, played, v.currentTime > 0.02, v.currentTime < 1, v.ended, log.join(',')].join(' ')"), "false yes true true false play,playing");
        eval(&mut h, "log = []; v.pause(); var held = v.currentTime;");
        spin(&mut h);
        std::thread::sleep(std::time::Duration::from_millis(10));
        assert_eq!(eval(&mut h, "[v.paused, v.currentTime === held, v.played.length, v.played.start(0), v.played.end(0) === held, log.join(',')].join(' ')"), "true true 1 0 true pause");
        // A seek to where nothing is buffered waits for data there.
        eval(&mut h, "log = []; v.currentTime = 10;");
        spin(&mut h);
        assert_eq!(eval(&mut h, "[v.seeking, v.currentTime, v.readyState, log.join(',')].join(' ')"), "true 10 1 seeking");
        eval(&mut h, &format!("log = []; sb.appendBuffer({});", second(10000)));
        spin(&mut h);
        assert_eq!(
            eval(&mut h, "[v.seeking, v.readyState, v.buffered.length, v.buffered.start(1), v.buffered.end(1), log.join(',')].join(' ')"),
            "false 3 2 10 11 updatestart,update,updateend,on,canplay,seeked"
        );
        // The end of the stream: the duration is the highest end time.
        eval(&mut h, "log = []; ms.endOfStream();");
        spin(&mut h);
        assert_eq!(eval(&mut h, "[ms.readyState, ms.duration, v.duration, v.seekable.end(0), v.readyState, log.join(',')].join(' ')"), "ended 11 11 11 4 sourceended,durationchange,canplaythrough");
        eval(&mut h, "log = []; v.currentTime = 11;");
        spin(&mut h);
        assert_eq!(eval(&mut h, "[v.ended, v.currentTime, v.paused, log.join(',')].join(' ')"), "true 11 true seeking,seeked,ended");
        // Removal reopens the source; the ranges follow.
        eval(&mut h, "log = []; sb.remove(0, 2);");
        assert_eq!(eval(&mut h, "[sb.updating, ms.readyState, t(function () { sb.remove(1, 0); })].join(' ')"), "true open InvalidStateError");
        spin(&mut h);
        assert_eq!(eval(&mut h, "[sb.updating, v.buffered.start(0), v.buffered.end(0), t(function () { sb.remove(1, 0); }), log.join(',')].join(' ')"), "false 2 4 TypeError sourceopen,updatestart,update,updateend,on");
        // Bytes that are no segment: the append error, then a decode error.
        eval(&mut h, "log = []; sb.appendBuffer(new Uint8Array([0, 0, 0, 4, 1, 2, 3, 4]));");
        spin(&mut h);
        assert_eq!(eval(&mut h, "[ms.readyState, v.error.code, sb.updating, log.join(',')].join(' ')"), "ended 3 false updatestart,error,updateend,on,sourceended,error");
        // Loading something else detaches the source.
        eval(&mut h, "log = []; v.removeAttribute('src'); v.load();");
        spin(&mut h);
        assert_eq!(
            eval(&mut h, "[ms.readyState, ms.sourceBuffers.length, isNaN(ms.duration), v.readyState, v.buffered.length, t(function () { sb.buffered; }), t(function () { sb.appendBuffer(new Uint8Array(1)); }), log.join(',')].join(' ')"),
            "closed 0 true 0 0 InvalidStateError InvalidStateError emptied,sourceclose"
        );
        // The tab is told the element shows nothing any more.
        let updates = h.take_video_updates();
        // (The load also puts the poster flag back up, told after it.)
        assert!(matches!(updates.iter().rfind(|u| !matches!(u, VideoUpdate::Poster(..))), Some(VideoUpdate::Gone(_))), "{updates:?}");
        assert!(!h.has_frame_callbacks());
        assert!(lines(&mut h).is_empty());
    }

    /// `document.all` lists every element; a clone made inside a
    /// template's contents is upgraded only once it is in the page.
    #[test]
    fn document_all_and_clones_in_template_contents() {
        let mut h = host();
        h.lend_document(browser_dom::parse_html(b"<!DOCTYPE html><body><div id=a><p></p></div></body>"), false, Default::default());
        assert_eq!(
            eval(&mut h, "var made = 0; class X extends HTMLElement { constructor() { super(); made++; } } customElements.define('x-a', X); \
                          var t = document.createElement('template'); t.innerHTML = '<x-a></x-a>'; \
                          var whole = t.content.cloneNode(true), inner = t.content.firstChild.cloneNode(true), before = [made, whole.firstChild instanceof X, inner instanceof X].join(); \
                          document.body.appendChild(whole); \
                          [document.all.length === document.getElementsByTagName('*').length, document.all[0] === document.documentElement, document.all instanceof HTMLCollection, \
                           before, made, document.body.lastChild instanceof X].join(' ')"),
            "true true true 0,false,false 1 true"
        );
        assert!(lines(&mut h).is_empty());
    }

    /// Web Animations: the timing model, the promises and the events.
    #[test]
    fn web_animations_timing_model() {
        let mut h = host();
        h.lend_document(browser_dom::parse_html(b"<!DOCTYPE html><body><div id=a></div><div id=b></div></body>"), false, Default::default());
        assert_eq!(
            eval(&mut h, "var el = document.getElementById('a'), log = []; \
                          var an = el.animate([{opacity: 0}, {opacity: '0.5', easing: 'ease-in'}, {opacity: 1}], {duration: 1000, fill: 'forwards', id: 'x'}); \
                          an.onfinish = function (e) { log.push('finish ' + e.currentTime + ' ' + e.isTrusted + ' ' + (e instanceof AnimationPlaybackEvent) + ' ' + (this === an)); }; \
                          an.finished.then(function (x) { log.push('finished ' + (x === an)); }); an.ready.then(function () { log.push('ready ' + an.startTime); }); \
                          var t = an.effect.getComputedTiming(), k = an.effect.getKeyframes(); \
                          [an.playState, an.pending, an.id, an.currentTime, an.startTime, an.timeline === document.timeline, an instanceof Animation, an instanceof EventTarget, \
                           an.effect instanceof KeyframeEffect, an.effect.target === el, t.duration, t.endTime, t.fill, t.progress, t.currentIteration, k.length, k[1].computedOffset, k[1].offset, \
                           k[1].easing, k[1].opacity, k[0].composite, el.getAnimations().length, document.getAnimations()[0] === an, an.effect.getTiming().duration, \
                           new KeyframeEffect(null, {opacity: [0, 1], left: ['0px', '1px', '2px']}, 5).getKeyframes().map(function (f) { return f.computedOffset + ':' + f.opacity + ':' + f.left; }).join('/')].join(' ')"),
            "running true x 0  true true true true true 1000 1000 forwards 0 0 3 0.5  ease-in 0.5 auto 1 true 1000 0:0:0px/0.5:undefined:1px/1:1:2px"
        );
        assert!(h.has_frame_callbacks());
        h.run_animation_frames(100_000.0);
        assert_eq!(eval(&mut h, "[an.pending, an.startTime, an.currentTime, an.playState, log.join(',')].join(' ')"), "false 100000 0 running ready 100000");
        h.run_animation_frames(100_250.0);
        assert_eq!(eval(&mut h, "[an.currentTime, an.effect.getComputedTiming().progress, document.timeline.currentTime].join(' ')"), "250 0.25 100250");
        assert!(h.has_frame_callbacks());
        h.run_animation_frames(101_500.0);
        assert_eq!(
            eval(&mut h, "[an.currentTime, an.playState, an.effect.getComputedTiming().progress, el.getAnimations().length, log.join(',')].join(' ')"),
            "1000 finished 1 1 ready 100000,finished true,finish 1000 true true true"
        );
        assert!(!h.has_frame_callbacks(), "a finished animation needs no frame");
        // A later animation of the same property replaces the first; pause,
        // seek, reverse, cancel and the errors.
        assert_eq!(
            eval(&mut h, "var t = function (f) { try { f(); return 'no'; } catch (e) { return e.name; } }; log = []; \
                          an.onremove = function () { log.push('remove ' + an.replaceState); }; \
                          var b = new Animation(new KeyframeEffect(el, {opacity: [1, 0]}, {duration: 400, fill: 'both', easing: 'steps(2, start)'}), document.timeline); \
                          b.oncancel = function (e) { log.push('cancel ' + e.currentTime); }; b.finished.catch(function (e) { log.push('rejected ' + e.name); }); \
                          var idle = b.playState; b.play(); b.pause(); var paused = [b.playState, b.pending].join(); b.currentTime = 100; b.playbackRate = 2; \
                          [idle, paused, b.currentTime, b.playState, b.effect.getComputedTiming().progress, b.effect.getTiming().easing, \
                           t(function () { new KeyframeEffect(el, [{offset: 1}, {offset: 0}]); }), t(function () { new KeyframeEffect(el, {opacity: 1}, {duration: -1}); }), \
                           t(function () { new KeyframeEffect(el, null, {easing: 'bogus'}); }), t(function () { new KeyframeEffect({}, null); }), t(function () { Animation(); }), \
                           t(function () { el.animate(null, {iterations: Infinity, duration: 10}).finish(); }), t(function () { new Animation(null, null).reverse(); }), \
                           t(function () { el.animate([], {pseudoElement: 'x'}); }), new DocumentTimeline({originTime: 500}).currentTime <= document.timeline.currentTime - 500, \
                           new KeyframeEffect(b.effect).getKeyframes().length, String(new KeyframeEffect(el, {opacity: 'bad'}).getKeyframes()[0].opacity)].join(' ')"),
            "idle paused,true 100 paused 0.5 steps(2, start) TypeError TypeError TypeError TypeError TypeError InvalidStateError InvalidStateError SyntaxError true 2 undefined"
        );
        h.run_animation_frames(102_000.0);
        h.run_animation_frames(102_100.0);
        assert_eq!(eval(&mut h, "[an.replaceState, el.getAnimations().indexOf(an), b.playState, log.join(',')].join(' ')"), "removed -1 paused remove removed");
        assert_eq!(eval(&mut h, "b.play(); b.finish(); var s = b.playState + ' ' + b.currentTime; b.reverse(); b.finished.catch(function (e) { log.push('rejected ' + e.name); }); b.cancel(); [s, b.playState, b.currentTime, b.playbackRate].join(' ')"), "finished 400 idle  -2");
        h.run_animation_frames(102_200.0);
        assert_eq!(eval(&mut h, "log.join(',')"), "remove removed,rejected AbortError,cancel null");
        assert!(lines(&mut h).is_empty());
    }

    /// DOM §5 ranges and the `Selection` object.
    #[test]
    fn ranges_and_selection() {
        let mut h = host();
        h.lend_document(
            browser_dom::parse_html(b"<!DOCTYPE html><body><div id=r><p id=a>hello <b id=b>bold</b> world</p><p id=c>second</p><p id=d>third</p></div></body>"),
            false,
            Default::default(),
        );
        assert_eq!(
            eval(&mut h, "var $ = id => document.getElementById(id); var r = document.createRange(); var s = [r instanceof Range, r instanceof AbstractRange, r.startContainer === document, r.collapsed, r.commonAncestorContainer === document]; \
                          var t = $('a').firstChild, bt = $('b').firstChild; r.setStart(t, 2); r.setEnd(bt, 2); s.push(r.toString(), r.collapsed, r.commonAncestorContainer.id, r.startOffset, r.endOffset); \
                          r.setEnd(t, 1); s.push(r.startOffset, r.collapsed); r.selectNode($('c')); s.push(r.startContainer.id, r.startOffset, r.endOffset, r.toString()); \
                          r.selectNodeContents($('a')); s.push(r.toString(), r.endOffset); r.collapse(true); s.push(r.collapsed, r.endOffset); \
                          r.setStartBefore($('c')); r.setEndAfter($('d')); s.push(r.toString(), r.startOffset, r.endOffset, r.intersectsNode($('c')), r.intersectsNode($('a')), r.isPointInRange($('c'), 0), r.comparePoint($('a'), 0), r.comparePoint($('r'), 3)); \
                          var o = new Range(); o.selectNode($('c')); s.push(r.compareBoundaryPoints(Range.START_TO_START, o), r.compareBoundaryPoints(Range.END_TO_END, o), r.compareBoundaryPoints(Range.START_TO_END, o), r.compareBoundaryPoints(Range.END_TO_START, o), Range.END_TO_START); s.join('|')"),
            "true|true|true|true|true|llo bo|false|a|2|2|1|true|r|1|2|second|hello bold world|3|true|0|secondthird|1|3|true|false|true|-1|0|0|1|1|-1|3"
        );
        // Contents: clone, extract, delete, insert, surround; live
        // boundary points.
        assert_eq!(
            eval(&mut h, "var x = document.createRange(); x.setStart(t, 2); x.setEnd(bt, 2); var copy = x.cloneContents(); var s2 = [copy.childNodes.length, copy.textContent, copy.lastChild.id, $('a').textContent]; \
                          var live = x.cloneRange(); var taken = x.extractContents(); s2.push(taken.textContent, $('a').innerHTML, x.collapsed, x.startContainer.id, x.startOffset, live.collapsed + ':' + live.startOffset + ':' + live.endOffset); \
                          var y = document.createRange(); y.selectNodeContents($('c')); var mark = document.createElement('u'); y.surroundContents(mark); s2.push($('c').innerHTML, y.toString(), y.startOffset, y.endOffset); \
                          y.selectNodeContents($('d').firstChild); y.setStart($('d').firstChild, 2); y.insertNode(document.createElement('i')); s2.push($('d').innerHTML); \
                          var z = document.createRange(); z.setStart($('r'), 1); z.setEnd($('r'), 3); $('r').insertBefore(document.createElement('hr'), $('a')); s2.push(z.startOffset, z.endOffset); \
                          $('c').remove(); s2.push(z.startOffset, z.endOffset); z.deleteContents(); s2.push($('r').children.length, z.collapsed); \
                          var f = document.createRange(); f.selectNodeContents($('r')); var frag = f.createContextualFragment('<td>x</td><b>y</b>'); s2.push(frag.childNodes.length, frag.firstChild.nodeName); \
                          var st = new StaticRange({startContainer: t, startOffset: 0, endContainer: t, endOffset: 1}); s2.push(st instanceof StaticRange, st instanceof AbstractRange, st.collapsed, st.endOffset, f.getClientRects().length); \
                          for (var g of [() => x.setStart(t, 99), () => x.selectNode(document), () => x.setStart(document.doctype, 0), () => x.compareBoundaryPoints(9, x), () => Range(), () => x.setStart(1, 0)]) { try { g(); s2.push('ok') } catch (e) { s2.push(e.name) } } s2.join('|')"),
            "2|llo bo|b|hello bold world|llo bo|he<b id=\\\"b\\\">ld</b> world|true|a|1|false:2:0|<u>second</u>|second|0|1|th<i></i>ird|2|4|2|3|2|true|2|#text|true|true|false|1|0|IndexSizeError|InvalidNodeTypeError|InvalidNodeTypeError|NotSupportedError|TypeError|TypeError"
        );
        assert_eq!(
            eval(&mut h, "var sel = getSelection(); var q = [sel instanceof Selection, sel === document.getSelection(), sel.rangeCount, sel.type, sel.anchorNode, sel.isCollapsed, String(sel)]; \
                          var w = $('a').lastChild; sel.collapse(w, 1); q.push(sel.type, sel.rangeCount, sel.anchorOffset, sel.focusNode === w); sel.extend(w, 4); q.push(sel.type, String(sel), sel.direction); \
                          sel.extend(w, 0); q.push(String(sel), sel.direction, sel.anchorOffset, sel.focusOffset, sel.getRangeAt(0).startOffset); sel.selectAllChildren($('a')); q.push(String(sel), sel.containsNode($('a').firstChild), sel.containsNode($('r'))); \
                          sel.setBaseAndExtent(w, 3, w, 1); q.push(String(sel), sel.direction); sel.collapseToStart(); q.push(sel.anchorOffset, sel.isCollapsed); sel.removeAllRanges(); q.push(sel.rangeCount); \
                          var nr = document.createRange(); nr.selectNode($('a')); sel.addRange(nr); q.push(sel.getRangeAt(0) === nr, sel.rangeCount); sel.removeRange(nr); q.push(sel.rangeCount); \
                          for (var g of [() => sel.getRangeAt(0), () => sel.collapseToEnd(), () => sel.collapse(w, 99)]) { try { g(); q.push('ok') } catch (e) { q.push(e.name) } } q.join('|')"),
            "true|true|0|None||true||Caret|1|1|true|Range|wor|forward| |backward|1|0|0|held world|true|false|wo|backward|1|true|0|true|1|0|IndexSizeError|InvalidStateError|IndexSizeError"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// DOM §6: `NodeFilter`, `TreeWalker`, `NodeIterator`.
    #[test]
    fn tree_walkers_and_node_iterators() {
        let mut h = host();
        h.lend_document(
            browser_dom::parse_html(b"<!DOCTYPE html><body><div id=r><p id=a>one<b id=b>two</b></p><!--c--><span id=s><i id=i></i></span><u id=u></u></div><em id=out></em></body>"),
            false,
            Default::default(),
        );
        assert_eq!(
            eval(&mut h, "var r = document.getElementById('r'); var nm = n => n === null ? 'null' : n.id || n.nodeName; \
                          var w = document.createTreeWalker(r, NodeFilter.SHOW_ELEMENT); var seen = []; var n; while ((n = w.nextNode())) seen.push(nm(n)); \
                          seen.push(nm(w.currentNode), nm(w.previousNode()), nm(w.parentNode()), nm(w.parentNode()), nm(w.firstChild()), nm(w.nextSibling()), \
                                    nm(w.nextSibling()), nm(w.previousSibling()), nm(w.lastChild()), nm(w.lastChild())); \
                          [seen.join(','), w instanceof TreeWalker, w.root === r, w.whatToShow, w.filter, NodeFilter.SHOW_ALL, NodeFilter.FILTER_SKIP, typeof NodeFilter].join('|')"),
            "a,b,s,i,u,u,i,s,r,a,s,u,s,i,null|true|true|1||4294967295|3|function"
        );
        // A filter: reject a subtree, skip an element; an object filter;
        // all node types; a filter that walks is an InvalidStateError.
        assert_eq!(
            eval(&mut h, "var w2 = document.createTreeWalker(r, NodeFilter.SHOW_ELEMENT, n => n.id === 'a' ? NodeFilter.FILTER_REJECT : n.id === 's' ? NodeFilter.FILTER_SKIP : NodeFilter.FILTER_ACCEPT); \
                          var s2 = []; while ((n = w2.nextNode())) s2.push(nm(n)); \
                          var w3 = document.createTreeWalker(r, NodeFilter.SHOW_TEXT | NodeFilter.SHOW_COMMENT, { acceptNode(n) { return 1; } }); var s3 = []; while ((n = w3.nextNode())) s3.push(n.nodeValue); \
                          var w4 = document.createTreeWalker(r, 0xFFFFFFFF, () => { w4.nextNode(); return 1; }); var e4; try { w4.nextNode(); } catch (x) { e4 = x.name; } \
                          var e5 = []; for (var f of [() => document.createTreeWalker(), () => document.createTreeWalker({}), () => document.createTreeWalker(r, 1, 5), () => { w.currentNode = null; }, \
                                                      () => TreeWalker.prototype.nextNode.call({}), () => new TreeWalker()]) { try { f(); e5.push('ok') } catch (x) { e5.push(x.name) } } \
                          w.currentNode = document.getElementById('out'); [s2.join(','), s3.join(','), e4, e5.join(','), nm(w.nextNode()), nm(w.currentNode)].join('|')"),
            "i,u|one,two,c|InvalidStateError|TypeError,TypeError,TypeError,TypeError,TypeError,TypeError|null|out"
        );
        // NodeIterator, and a removal moving its reference.
        assert_eq!(
            eval(&mut h, "var it = document.createNodeIterator(r, NodeFilter.SHOW_ELEMENT); var s6 = [nm(it.referenceNode), it.pointerBeforeReferenceNode]; \
                          s6.push(nm(it.nextNode()), nm(it.nextNode()), nm(it.nextNode()), nm(it.referenceNode), it.pointerBeforeReferenceNode, nm(it.previousNode()), it.pointerBeforeReferenceNode, nm(it.nextNode())); \
                          document.getElementById('a').remove(); s6.push(nm(it.referenceNode), it.pointerBeforeReferenceNode, nm(it.nextNode()), nm(it.nextNode()), nm(it.nextNode()), nm(it.nextNode()), nm(it.previousNode())); \
                          it.detach(); [s6.join(','), it instanceof NodeIterator, it.root === r, it.whatToShow].join('|')"),
            "r,true,r,a,b,b,false,b,true,b,r,false,s,i,u,null,u|true|true|1"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// A `<script>` a script inserts is prepared (HTML §4.12.1): an inline
    /// classic one runs where it is inserted, an external one and a
    /// module are asked of the tab; the element's members;
    /// `document.currentScript`.
    #[test]
    fn inserted_scripts_run_and_script_elements_reflect() {
        let mut h = host();
        let doc = browser_dom::parse_html(b"<!DOCTYPE html><head></head><body><script id=parsed>window.parsed = (window.parsed || 0) + 1;</script></body>");
        h.lend_document(doc, false, Default::default());
        h.run_script("var mk = (code, id) => { var s = document.createElement('script'); if (id) s.id = id; if (code != null) s.textContent = code; return s; }; window.n = 0;");
        // Inline: runs inside the insertion, with currentScript; once.
        assert_eq!(
            eval(
                &mut h,
                "var s = mk('window.n++; window.cur = document.currentScript.id;', 'dyn'); var before = [window.n, String(document.currentScript)]; \
                 document.head.appendChild(s); var after = [window.n, window.cur, String(document.currentScript)]; document.body.appendChild(s); \
                 document.body.appendChild(s.cloneNode(true)); before.concat(after, [window.n]).join()"
            ),
            "0,null,1,dyn,null,1"
        );
        // What does not run: detached, a data block, nomodule, markup set
        // through innerHTML, a parser's script moved, for/event of another
        // target; an empty one runs when it gets its text.
        assert_eq!(
            eval(
                &mut h,
                "var loose = document.createElement('div'); loose.appendChild(mk('window.n++')); var d = mk('window.n++'); d.type = 'text/plain'; document.head.append(d); \
                 var nm = mk('window.n++'); nm.noModule = true; document.head.append(nm); var box = document.createElement('div'); \
                 box.innerHTML = '<script>window.n++<\\/script>'; document.body.append(box); document.head.append(document.getElementById('parsed')); \
                 var fe = mk('window.n++'); fe.htmlFor = 'document'; fe.event = 'onload'; document.head.append(fe); var a = window.n; \
                 var late = mk(null); document.head.append(late); var b = window.n; late.append('window.n++'); var c = window.n; late.append(' window.n++'); \
                 var ok = mk('window.n++'); ok.htmlFor = ' WINDOW '; ok.event = 'onload()'; document.head.append(ok); \
                 var nested = mk('document.head.append(mk(\"window.order = (window.order || \\'\\') + \\'in\\';\")); window.order += \\'out\\';'); document.head.append(nested); \
                 [a, b, c, window.n, window.order, window.parsed === document.getElementById('parsed')].join()"
            ),
            // (`window.parsed` is still the element of that id: its script
            // never set the number.)
            "1,1,2,3,inout,true"
        );
        // A script that throws is reported, and its inserter goes on.
        assert_eq!(eval(&mut h, "document.head.append(mk('throw new RangeError(\"inline boom\")')); 'went on'"), "went on");
        let reported = lines(&mut h);
        assert!(reported.len() == 1 && reported[0].contains("inline boom"), "{reported:?}");
        // External scripts and modules are asked of the tab: as soon as
        // possible by default, in order after `async = false`.
        let _ = h.take_requests();
        h.run_script(
            "var e1 = mk(null); e1.src = '/a.js'; document.head.append(e1); var e2 = mk(null); e2.async = false; e2.src = 'b.js?x=1'; e2.referrerPolicy = 'origin'; \
             document.head.append(e2); var e3 = mk(null); e3.type = 'module'; e3.src = 'https://other.test/m.js'; document.head.append(e3); \
             var e4 = mk('export {}'); e4.type = 'module'; document.head.append(e4); var e5 = mk(null); e5.setAttribute('src', ''); document.head.append(e5); \
             var e6 = mk(null); document.head.append(e6); e6.src = '/late.js'; e6.src = '/again.js'; var e7 = mk(null); e7.src = '/never.js';",
        );
        let asked: Vec<String> = h
            .take_requests()
            .into_iter()
            .map(|r| match r {
                HostRequest::LoadScript { url, module, in_order, policy, .. } => format!("load {url} module={module} ordered={in_order} {policy:?}"),
                HostRequest::InlineModule { source, in_order, .. } => format!("inline module {source:?} ordered={in_order}"),
                HostRequest::ScriptError { .. } => "error".to_owned(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            asked,
            [
                "load https://example.test/a.js module=false ordered=false Empty",
                "load https://example.test/app/b.js?x=1 module=false ordered=true Origin",
                "load https://other.test/m.js module=true ordered=false Empty",
                "inline module \"export {}\" ordered=false",
                "error",
                "load https://example.test/late.js module=false ordered=false Empty",
            ]
        );
        // The members.
        assert_eq!(
            eval(
                &mut h,
                "var p = document.getElementById('parsed'), f = mk('a = 1;'); f.append(document.createElement('b'), 'b = 2;'); \
                 [e2.src, mk(null).src === '', e2.getAttribute('src'), p.async, mk(null).async, e2.async, e2.hasAttribute('async'), (e2.async = true, e2.getAttribute('async') === ''), \
                  (e2.async = false, e2.hasAttribute('async')), e2.async, (p.defer = true, p.hasAttribute('defer')), p.noModule, e3.type, (p.charset = 'utf-8', p.getAttribute('charset')), \
                  String(p.crossOrigin), (p.crossOrigin = 'bogus', p.crossOrigin), (p.crossOrigin = 'USE-CREDENTIALS', p.crossOrigin), (p.crossOrigin = null, p.hasAttribute('crossorigin')), \
                  e2.referrerPolicy, (p.referrerPolicy = 'nope', p.referrerPolicy === ''), p.fetchPriority, (p.fetchPriority = 'HIGH', p.fetchPriority), \
                  (p.integrity = 'sha256-x', p.getAttribute('integrity')), (p.htmlFor = 'w', p.getAttribute('for')), (p.event = 'e', p.getAttribute('event')), \
                  f.text, (f.text = 'c = 3;', f.childNodes.length), f.text, HTMLScriptElement.supports('classic'), HTMLScriptElement.supports('module'), \
                  HTMLScriptElement.supports('importmap'), 'src' in HTMLScriptElement.prototype, 'src' in HTMLElement.prototype].join()"
            ),
            "https://example.test/app/b.js?x=1,true,b.js?x=1,false,true,false,false,true,false,false,true,false,module,utf-8,null,anonymous,use-credentials,false,\
             origin,true,auto,high,sha256-x,w,e,a = 1;b = 2;,1,c = 3;,true,true,false,true,false"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// `a` and `area` (the hyperlink's URL and its parts), `img`'s
    /// reflecting members, `Image` and `Option` (HTML §4.6.3, §4.8.3).
    #[test]
    fn links_and_images_reflect_and_the_legacy_constructors_make_elements() {
        let mut h = host();
        let doc = browser_dom::parse_html(
            b"<!DOCTYPE html><body><a id=a href='../x/y.html?q=1#top' target=_blank rel='noopener nofollow' download=f.txt>Link <b>text</b></a>\
              <a id=none></a><a id=bad href='http://[bad'></a><map><area id=ar href=/area alt=Area shape=rect coords='0,0,1,1'></map>\
              <img id=i src=pic.png alt=Alt srcset='a.png 2x' sizes=100vw usemap=#m ismap crossorigin loading=LAZY width=40></body>",
        );
        h.lend_document(doc, false, Default::default());
        h.run_script("var $ = id => document.getElementById(id), nameOf = f => { try { f(); return 'no' } catch (e) { return e.name } };");
        // The hyperlink: its URL against the base, and each part.
        assert_eq!(
            eval(
                &mut h,
                "var a = $('a'); [a.href, a.origin, a.protocol, a.host, a.hostname, a.port === '', a.pathname, a.search, a.hash, a.username === '', a.password === '', \
                  String(a), a + '' === a.href, a.target, a.rel, a.download, a.text, a.getAttribute('href')].join()"
            ),
            "https://example.test/x/y.html?q=1#top,https://example.test,https:,example.test,example.test,true,/x/y.html,?q=1,#top,true,true,\
             https://example.test/x/y.html?q=1#top,true,_blank,noopener nofollow,f.txt,Link text,../x/y.html?q=1#top"
        );
        // Without an href, and with one that does not parse.
        assert_eq!(
            eval(
                &mut h,
                "var n = $('none'), b = $('bad'); [n.href === '', n.protocol, n.host === '', n.pathname === '', n.origin === '', (n.hash = '#x', n.hasAttribute('href')), \
                  b.href, b.protocol, b.hostname === '', (b.search = '?z', b.getAttribute('href'))].join()"
            ),
            "true,:,true,true,true,false,http://[bad,:,true,http://[bad"
        );
        // Writing a part rewrites the href; writing href keeps what is given.
        assert_eq!(
            eval(
                &mut h,
                "a.hash = 'frag'; var w = [a.getAttribute('href')]; a.search = 'a=b c'; a.pathname = '/p q'; a.port = '8443'; a.hostname = 'other.test'; a.protocol = 'http'; \
                 w.push(a.href); a.host = 'h.test:81'; a.username = 'u'; a.password = 'p'; w.push(a.href, a.origin); a.origin = 'https://no.test'; w.push(a.origin); \
                 a.href = 'rel.html'; w.push(a.getAttribute('href'), a.href); a.text = 'new'; a.target = 't'; a.rel = 'r'; a.hreflang = 'de'; a.type = 'text/html'; \
                 a.referrerPolicy = 'ORIGIN'; w.concat([a.childNodes.length, a.textContent, a.getAttribute('target'), a.getAttribute('rel'), a.hreflang, a.type, \
                   a.referrerPolicy, a.getAttribute('referrerpolicy'), 'href' in HTMLAnchorElement.prototype, 'href' in HTMLElement.prototype]).join()"
            ),
            "https://example.test/x/y.html?q=1#frag,http://other.test:8443/p%20q?a=b%20c#frag,http://u:p@h.test:81/p%20q?a=b%20c#frag,http://h.test:81,http://h.test:81,\
             rel.html,https://example.test/app/rel.html,1,new,t,r,de,text/html,origin,ORIGIN,true,false"
        );
        assert_eq!(
            eval(&mut h, "var ar = $('ar'); [ar.href, ar.pathname, ar.alt, ar.shape, ar.coords, ar.noHref, String(ar), 'text' in ar, nameOf(() => HTMLAnchorElement.prototype.__lookupGetter__('href').call(ar) && 'no')].join()"),
            "https://example.test/area,/area,Area,rect,0,0,1,1,false,https://example.test/area,false,no"
        );
        // img: what reflects an attribute; with no image and no layout,
        // sizes are 0 and it is not complete.
        assert_eq!(
            eval(
                &mut h,
                "var i = $('i'); [i.src, i.getAttribute('src'), i.alt, i.srcset, i.sizes, i.useMap, i.isMap, i.crossOrigin, i.loading, i.decoding, i.fetchPriority, \
                  i.referrerPolicy === '', i.naturalWidth, i.naturalHeight, typeof i.complete, i.x, i.y, i.hspace, (i.hspace = 7, i.getAttribute('hspace')), \
                  (i.width = 55.9, i.getAttribute('width')), (i.height = '12', i.getAttribute('height')), (i.src = 'q.png', i.getAttribute('src')), i.src, \
                  (i.alt = 'B', i.getAttribute('alt')), (i.loading = 'eager', i.loading), (i.crossOrigin = null, i.hasAttribute('crossorigin')), String(i.crossOrigin), \
                  (i.isMap = false, i.hasAttribute('ismap')), typeof i.decode, i.currentSrc === '' || typeof i.currentSrc].join()"
            ),
            "https://example.test/app/pic.png,pic.png,Alt,a.png 2x,100vw,#m,true,anonymous,lazy,auto,auto,true,0,0,boolean,0,0,0,7,55,12,q.png,https://example.test/app/q.png,\
             B,eager,false,null,false,function,true"
        );
        // Image and Option.
        assert_eq!(
            eval(
                &mut h,
                "var im = new Image(), sized = new Image(30, 20), blank = document.createElement('img'); \
                 [im instanceof HTMLImageElement, im instanceof Image, im.localName, im.getAttributeNames().length, sized.getAttribute('width'), sized.getAttribute('height'), \
                  Image.prototype === HTMLImageElement.prototype, Image.name, Image.length, nameOf(() => Image()), blank.complete, im.complete, im.src === '', \
                  (im.src = '/z.png', im.src), Object.keys(window).includes('Image')].join()"
            ),
            "true,true,img,0,30,20,true,Image,0,TypeError,true,true,true,https://example.test/z.png,false"
        );
        assert_eq!(
            eval(
                &mut h,
                "var o = new Option('Text', 'v', true, false), plain = new Option(), sel = new Option('s', undefined, false, true); \
                 [o instanceof HTMLOptionElement, o.textContent, o.getAttribute('value'), o.hasAttribute('selected'), o.selected, plain.childNodes.length, plain.hasAttribute('value'), \
                  sel.selected, sel.hasAttribute('selected'), Option.prototype === HTMLOptionElement.prototype, nameOf(() => Option())].join()"
            ),
            "true,Text,v,true,false,0,false,true,false,true,TypeError"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// The members every HTML element reflects its attributes through
    /// (HTML §3.2.6, §6), the ARIA ones of every element, and `click()`.
    #[test]
    fn html_elements_reflect_their_global_attributes_and_click() {
        let mut h = host();
        let doc = browser_dom::parse_html(
            b"<!DOCTYPE html><body><div id=d title=T lang=en DIR=RTL hidden tabindex=3 accesskey=k></div><p id=p></p>\
              <a id=a href=/x>l</a><a id=n>n</a><img id=i><button id=b></button><input id=dis disabled><details><summary id=s1></summary><summary id=s2></summary></details>\
              <section id=ed contenteditable><span id=in></span><span id=out contenteditable=false><b id=deep></b></span></section>\
              <div spellcheck=false translate=no><i id=inh></i></div><svg id=svg aria-label=pic></svg>\
              <form id=f><input type=checkbox id=c><button id=sub></button></form></body>",
        );
        h.lend_document(doc, false, Default::default());
        h.run_script("var $ = id => document.getElementById(id), nameOf = f => { try { f(); return 'no' } catch (e) { return e.name } };");
        // Reading: strings, keywords in their canonical case, flags.
        assert_eq!(
            eval(
                &mut h,
                "var d = $('d'), p = $('p'); [d.title, d.lang, d.dir, d.hidden, d.tabIndex, d.accessKey, p.title === '', p.lang === '', p.dir === '', p.hidden, p.tabIndex, \
                  p.autofocus, p.inert, p.inputMode === '', p.enterKeyHint === '', p.nonce === '', 'title' in HTMLElement.prototype, 'title' in Element.prototype, \
                  Object.keys(HTMLElement.prototype).includes('hidden')].join()"
            ),
            "T,en,rtl,true,3,k,true,true,true,false,-1,false,false,true,true,true,true,false,true"
        );
        // Writing goes to the attribute, as given; a bad keyword reads empty.
        assert_eq!(
            eval(
                &mut h,
                "p.title = 'x'; p.lang = 'de'; p.dir = 'LTR'; p.tabIndex = '7.9'; p.accessKey = 'q'; p.autofocus = 1; p.inert = true; p.inputMode = 'NUMERIC'; \
                 p.enterKeyHint = 'bogus'; var w = [p.getAttribute('title'), p.getAttribute('lang'), p.getAttribute('dir'), p.dir, p.getAttribute('tabindex'), p.tabIndex, \
                  p.getAttribute('accesskey'), p.getAttribute('autofocus') === '', p.hasAttribute('inert'), p.getAttribute('inputmode'), p.inputMode, \
                  p.getAttribute('enterkeyhint'), p.enterKeyHint === '']; p.autofocus = 0; p.inert = false; p.dir = 'sideways'; \
                 w.concat([p.hasAttribute('autofocus'), p.hasAttribute('inert'), p.dir === '', p.getAttribute('dir')]).join()"
            ),
            "x,de,LTR,ltr,7,7,q,true,true,NUMERIC,numeric,bogus,true,false,false,true,sideways"
        );
        // hidden: a flag, with `until-found` kept.
        assert_eq!(
            eval(
                &mut h,
                "var hs = []; for (var v of [true, 'until-found', 'UNTIL-FOUND', 'yes', 1, 0, NaN, '', null, false, undefined]) { p.hidden = v; \
                   hs.push(String(p.hidden) + '/' + String(p.getAttribute('hidden'))); } hs.join(' ')"
            ),
            "true/ until-found/until-found until-found/until-found true/ true/ false/null false/null false/null false/null false/null false/null"
        );
        // tabIndex without the attribute: 0 where focus goes anyway.
        assert_eq!(
            eval(
                &mut h,
                "[$('a').tabIndex, $('n').tabIndex, $('b').tabIndex, $('dis').tabIndex, $('s1').tabIndex, $('s2').tabIndex, $('ed').tabIndex, $('in').tabIndex, \
                  $('i').tabIndex, (p.setAttribute('tabindex', 'x'), p.tabIndex), (p.setAttribute('tabindex', ' -2abc'), p.tabIndex)].join()"
            ),
            "0,-1,0,0,0,-1,0,-1,-1,-1,-2"
        );
        // draggable, spellcheck, translate, contentEditable.
        assert_eq!(
            eval(
                &mut h,
                "var e = $('ed'), q = $('n'); [$('a').draggable, q.draggable, $('i').draggable, (q.draggable = true, q.getAttribute('draggable')), q.tabIndex, \
                  (q.draggable = false, q.getAttribute('draggable')), $('inh').spellcheck, $('inh').translate, q.spellcheck, q.translate, \
                  (q.spellcheck = false, q.getAttribute('spellcheck')), (q.translate = false, q.getAttribute('translate')), (q.translate = true, q.getAttribute('translate')), \
                  e.contentEditable, e.isContentEditable, $('in').contentEditable, $('in').isContentEditable, $('out').contentEditable, $('out').isContentEditable, \
                  $('deep').isContentEditable, q.isContentEditable, (q.contentEditable = 'PLAINTEXT-ONLY', q.getAttribute('contenteditable')), q.isContentEditable, \
                  (q.contentEditable = 'inherit', q.hasAttribute('contenteditable')), nameOf(() => { q.contentEditable = 'maybe' }), (q.isContentEditable = true, q.isContentEditable)].join()"
            ),
            "true,false,true,true,0,false,false,false,true,true,false,no,yes,true,true,inherit,true,false,false,false,false,plaintext-only,true,false,SyntaxError,false"
        );
        // nonce: what a script sets is read back, the attribute stays.
        assert_eq!(
            eval(
                &mut h,
                "q.setAttribute('nonce', 'a1'); var n1 = q.nonce; q.nonce = 'b2'; var n2 = [q.nonce, q.getAttribute('nonce')]; q.setAttribute('nonce', 'c3'); [n1, n2, q.nonce].join()"
            ),
            "a1,b2,a1,c3"
        );
        // ARIA: null when absent, on every element; null removes.
        assert_eq!(
            eval(
                &mut h,
                "var s = $('svg'); [s.ariaLabel, String(s.ariaHidden), String(s.role), (s.role = 'img', s.getAttribute('role')), (s.ariaHidden = true, s.getAttribute('aria-hidden')), \
                  (s.ariaLabel = null, s.hasAttribute('aria-label')), (s.role = undefined, s.hasAttribute('role')), 'ariaLabel' in Element.prototype, 'title' in s, \
                  (p.ariaValueNow = 5, p.getAttribute('aria-valuenow'))].join()"
            ),
            "pic,null,null,img,true,false,false,true,false,5"
        );
        // click(): an untrusted, bubbling click with its activation; not
        // on a disabled control; not from inside itself.
        assert_eq!(
            eval(
                &mut h,
                "var seen = []; document.addEventListener('click', ev => seen.push([ev.target.id, ev.isTrusted, ev.bubbles, ev.cancelable, ev.composed, ev instanceof MouseEvent, \
                   ev.detail, ev.view === window].join('/'))); var c = $('c'); c.click(); var first = [c.checked, seen.join(' ')]; seen = []; \
                 c.addEventListener('click', ev => ev.preventDefault(), { once: true }); c.click(); first.push(c.checked, seen.length); seen = []; \
                 $('dis').click(); first.push(seen.length); var again = 0; p.addEventListener('click', () => { again++; p.click(); }); p.click(); first.push(again); \
                 var submitted = 0; $('f').addEventListener('submit', ev => { submitted++; ev.preventDefault(); }); $('sub').click(); first.push(submitted, typeof p.click, \
                 nameOf(() => HTMLElement.prototype.click.call($('svg')))); first.join()"
            ),
            "true,c/false/true/true/true/true/0/true,true,1,0,1,1,function,TypeError"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// `element.attributes`, `Attr` and the attribute node methods (DOM
    /// §4.9.1, §4.9.2).
    #[test]
    fn attributes_are_a_live_map_of_attr_nodes() {
        let mut h = host();
        let doc = browser_dom::parse_html(
            b"<!DOCTYPE html><body><div id=d class='a b' data-x=1 Title=T></div><p id=other></p>\
              <svg viewBox='0 0 1 1' xlink:href='#x'></svg></body>",
        );
        h.lend_document(doc, false, Default::default());
        // The map: indexed, named, iterable, the same object each time.
        assert_eq!(
            eval(
                &mut h,
                "var nameOf = f => { try { f(); return 'no' } catch (e) { return e.name } }; \
                 var d = document.getElementById('d'), m = d.attributes; \
                 [m === d.attributes, m instanceof NamedNodeMap, Object.prototype.toString.call(m), m.length, Array.from(m).map(a => a.name).join('+'), [...m].length, \
                  m[0].name, m[0] === m[0], m.id === m[0], m.item(1).value, m.item(9), m[9], m.getNamedItem('CLASS') === m[1], m.getNamedItem('nope'), \
                  'id' in m, 0 in m, 9 in m, 'nope' in m, Object.keys(m).join('+'), Object.getOwnPropertyNames(m).join('+'), typeof m.item, \
                  nameOf(() => new NamedNodeMap()), nameOf(() => new Attr())].join()"
            ),
            "true,true,[object NamedNodeMap],4,id+class+data-x+title,4,id,true,true,a b,,,true,,true,true,false,false,0+1+2+3,0+1+2+3+id+class+data-x+title,function,TypeError,TypeError"
        );
        // An Attr: a Node of type 2 that reads and writes its element's attribute.
        assert_eq!(
            eval(
                &mut h,
                "var a = m[0]; var facts = [a instanceof Attr, a instanceof Node, Object.prototype.toString.call(a), a.nodeType, a.nodeName, a.name, a.localName, \
                  String(a.prefix), String(a.namespaceURI), a.value, a.ownerElement === d, a.specified, a.ownerDocument === document, String(a.parentNode), a.isConnected, \
                  a.hasChildNodes(), a === d.getAttributeNode('ID'), a.getRootNode() === a]; \
                 d.setAttribute('id', 'e'); facts.push(a.value); a.value = 'f'; facts.push(d.id); a.nodeValue = null; facts.push(d.getAttribute('id') === ''); \
                 a.textContent = 'g'; facts.push(d.id, a.nodeValue, a.textContent); facts.join()"
            ),
            "true,true,[object Attr],2,id,id,id,null,null,d,true,true,true,null,false,false,true,true,e,f,true,g,g,g"
        );
        // Removed, it keeps its value and has no element; set again, it is
        // the element's attribute once more.
        assert_eq!(
            eval(
                &mut h,
                "d.removeAttribute('id'); var gone = [String(a.ownerElement), a.value, m.length, String(d.getAttributeNode('id'))]; a.value = 'z'; \
                 gone.push(d.hasAttribute('id'), String(d.setAttributeNode(a)), d.getAttribute('id'), a.ownerElement === d, d.getAttributeNode('id') === a, \
                   d.setAttributeNode(a) === a, Array.from(m).map(x => x.name).join('+')); gone.join()"
            ),
            "null,g,3,null,false,null,z,true,true,true,class+data-x+title+id"
        );
        // An attribute replaced by a node keeps its place; the old node is
        // let go with its value; a node in use elsewhere is refused.
        assert_eq!(
            eval(
                &mut h,
                "var n = document.createAttribute('CLASS'); n.value = 'c'; var was = m.class; var old = d.setAttributeNode(n); \
                 var other = document.getElementById('other'); \
                 [n.name, old === was, old.value, String(old.ownerElement), d.className, m.class === n, Array.from(m).map(x => x.name).join('+'), \
                  nameOf(() => other.setAttributeNode(n)), String(other.setAttributeNode(n.cloneNode())), other.className, n.cloneNode().isEqualNode(n), n.cloneNode() === n, \
                  n.isEqualNode(a), n.isEqualNode(null), n.isSameNode(n), d.removeAttributeNode(n) === n, d.hasAttribute('class'), String(n.ownerElement), \
                  nameOf(() => d.removeAttributeNode(n)), nameOf(() => m.removeNamedItem('nope')), m.removeNamedItem('data-x').value, m.length, \
                  nameOf(() => d.setAttributeNode({})), nameOf(() => m.setNamedItem())].join()"
            ),
            "class,true,a b,null,c,true,class+data-x+title+id,InUseAttributesError,null,c,true,false,false,false,true,true,false,null,NotFoundError,NotFoundError,1,2,TypeError,TypeError"
        );
        // Every way an attribute goes lets its node go: `dataset`, `classList`.
        assert_eq!(
            eval(
                &mut h,
                "d.dataset.k = 'v'; var k = d.getAttributeNode('data-k'); delete d.dataset.k; d.className = 'q'; var c = m.class; d.classList.add('r'); \
                 [String(k.ownerElement), k.value, c.value, c.ownerElement === d].join()"
            ),
            "null,v,q r,true"
        );
        // Namespaced attributes, and names as written outside HTML.
        assert_eq!(
            eval(
                &mut h,
                "var s = document.querySelector('svg'), x = s.getAttributeNodeNS('http://www.w3.org/1999/xlink', 'href'); \
                 [x.name, x.prefix, x.localName, x.namespaceURI, x.value, s.attributes['xlink:href'] === x, s.attributes.viewBox.value, s.attributes.getNamedItem('viewbox'), \
                  String(s.attributes.getNamedItemNS(null, 'viewBox').namespaceURI), s.attributes.removeNamedItemNS('http://www.w3.org/1999/xlink', 'href') === x, \
                  String(x.ownerElement), x.value, s.attributes.length].join()"
            ),
            "xlink:href,xlink,href,http://www.w3.org/1999/xlink,#x,true,0 0 1 1,,null,true,null,#x,1"
        );
        assert_eq!(
            eval(
                &mut h,
                "var q = document.createAttributeNS('http://example.test/ns', 'p:Loc'); \
                 [q.name, q.prefix, q.localName, q.namespaceURI, q.value, String(q.ownerElement), nameOf(() => document.createAttribute('')), nameOf(() => document.createAttribute()), \
                  nameOf(() => document.createAttributeNS('', 'a:b')), nameOf(() => document.createAttributeNS('http://example.test/', 'xmlns')), \
                  nameOf(() => document.createAttributeNS('http://example.test/', 'xml:a')), nameOf(() => document.createAttributeNS('http://www.w3.org/2000/xmlns/', 'a')), \
                  nameOf(() => document.createAttributeNS(null, 'a b')), document.createAttributeNS(null, 'Plain').name, \
                  (s.setAttributeNodeNS(q), s.getAttributeNS('http://example.test/ns', 'Loc') === ''), s.attributes['p:Loc'] === q].join()"
            ),
            "p:Loc,p,Loc,http://example.test/ns,,null,InvalidCharacterError,TypeError,NamespaceError,NamespaceError,NamespaceError,NamespaceError,InvalidCharacterError,Plain,true,true"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// `customElements`: `define()` with its checks and the order it reads
    /// a constructor in, `get`, `getName`, `whenDefined` (HTML §4.13.4).
    #[test]
    fn custom_element_registry_defines_and_answers() {
        let mut h = host();
        h.lend_document(browser_dom::parse_html(b"<!DOCTYPE html><body></body>"), false, Default::default());
        assert_eq!(
            eval(
                &mut h,
                "var nameOf = f => { try { f(); return 'no' } catch (e) { return e.name } }; \
                 [typeof customElements, customElements instanceof CustomElementRegistry, Object.prototype.toString.call(customElements), \
                  customElements === window.customElements, Object.keys(CustomElementRegistry.prototype).sort().join('+'), customElements.define.length, \
                  nameOf(() => customElements.define.call({}, 'a-b', class extends HTMLElement {}))].join()"
            ),
            "object,true,[object CustomElementRegistry],true,define+get+getName+upgrade+whenDefined,2,TypeError"
        );
        // What define() refuses, each with its exception; a refused name stays free.
        assert_eq!(
            eval(
                &mut h,
                "class Used extends HTMLElement {} customElements.define('x-used', Used); \
                 var proto = cb => { var C = function () {}; C.prototype = cb; return C; }; \
                 [nameOf(() => customElements.define('x-a')), nameOf(() => customElements.define('x-a', 1)), nameOf(() => customElements.define('x-a', () => {})), \
                  nameOf(() => customElements.define('nohyphen', class extends HTMLElement {})), nameOf(() => customElements.define('X-a', class extends HTMLElement {})), \
                  nameOf(() => customElements.define('font-face', class extends HTMLElement {})), nameOf(() => customElements.define('x-used', class extends HTMLElement {})), \
                  nameOf(() => customElements.define('x-again', Used)), nameOf(() => customElements.define('x-a', class extends HTMLElement {}, { extends: 'x-used' })), \
                  nameOf(() => customElements.define('x-a', class extends HTMLElement {}, { extends: 'nosuchelement' })), \
                  nameOf(() => customElements.define('x-a', class extends HTMLElement {}, 5)), nameOf(() => customElements.define('x-a', proto(1))), \
                  nameOf(() => customElements.define('x-a', proto({ connectedCallback: 1 }))), \
                  nameOf(() => customElements.define('x-a', class extends HTMLElement { static observedAttributes = 5; attributeChangedCallback() {} })), \
                  nameOf(() => customElements.define('x-a', class extends HTMLElement { static get disabledFeatures() { throw new RangeError('mine') } })), \
                  nameOf(() => customElements.define('x-a', class extends HTMLElement { static get formAssociated() { customElements.define('x-nested', class extends HTMLElement {}); } })), \
                  customElements.get('x-a'), customElements.get('x-nested'), nameOf(() => customElements.define('x-a', class extends HTMLElement {})), typeof customElements.get('x-a')].join()"
            ),
            "TypeError,TypeError,TypeError,SyntaxError,SyntaxError,SyntaxError,NotSupportedError,NotSupportedError,NotSupportedError,NotSupportedError,\
             TypeError,TypeError,TypeError,TypeError,RangeError,NotSupportedError,,,no,function"
        );
        // The order a constructor is read in: its prototype, the five
        // callbacks, observedAttributes only with an attributeChangedCallback,
        // disabledFeatures, formAssociated, the form callbacks only then.
        assert_eq!(
            eval(
                &mut h,
                "var order = []; var C = function () {}; \
                 C.prototype = new Proxy({}, { get(t, k) { if (typeof k === 'string') order.push('p.' + k); return undefined; } }); \
                 customElements.define('x-order', new Proxy(C, { get(t, k, r) { if (typeof k === 'string') order.push('c.' + k); return Reflect.get(t, k, r); } })); \
                 order.join(' ')"
            ),
            "c.prototype p.connectedCallback p.disconnectedCallback p.connectedMoveCallback p.adoptedCallback p.attributeChangedCallback c.disabledFeatures c.formAssociated"
        );
        assert_eq!(
            eval(
                &mut h,
                "order = []; customElements.define('x-form', class extends HTMLElement { \
                   static get observedAttributes() { order.push('observed'); return new Set(['x']); } static get disabledFeatures() { order.push('disabled'); return ['shadow']; } \
                   static get formAssociated() { order.push('form'); return 1; } attributeChangedCallback() {} \
                   get formAssociatedCallback() { order.push('fa'); } get formResetCallback() { order.push('fr'); } \
                   get formDisabledCallback() { order.push('fd'); } get formStateRestoreCallback() { order.push('fs'); } }); order.join(' ')"
            ),
            "observed disabled form fa fr fd fs"
        );
        // get, getName, whenDefined.
        assert_eq!(
            eval(
                &mut h,
                "[customElements.get('x-used') === Used, customElements.get('x-none'), customElements.getName(Used), customElements.getName(class {}), \
                  nameOf(() => customElements.getName(1)), nameOf(() => customElements.get())].join()"
            ),
            "true,,x-used,,TypeError,TypeError"
        );
        assert_eq!(
            eval(
                &mut h,
                "var seen = []; var pending = customElements.whenDefined('x-later'); \
                 pending.then(c => seen.push('later:' + (c === Later))); customElements.whenDefined('x-used').then(c => seen.push('used:' + (c === Used))); \
                 customElements.whenDefined('bad').catch(e => seen.push('bad:' + e.name)); \
                 var same = pending === customElements.whenDefined('x-later'); class Later extends HTMLElement {} customElements.define('x-later', Later); \
                 [same, pending instanceof Promise, pending !== customElements.whenDefined('x-later'), seen.length].join()"
            ),
            "true,true,true,0"
        );
        assert_eq!(eval(&mut h, "seen.sort().join()"), "bad:SyntaxError,later:true,used:true");
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// Custom elements are constructed and upgraded: `new`, `createElement`,
    /// the elements already in the document when `define()` runs,
    /// `customElements.upgrade`, and what a failing constructor leaves.
    #[test]
    fn custom_elements_construct_and_upgrade() {
        let mut h = host();
        let doc = browser_dom::parse_html(
            b"<!DOCTYPE html><body><x-early a=1 b=2></x-early><div><x-early></x-early></div><x-bad></x-bad><x-twice></x-twice><x-other></x-other>\
              <section is=fancy-section></section><section></section></body>",
        );
        h.lend_document(doc, false, Default::default());
        // define() upgrades the document's elements of that name in tree
        // order: the constructor, then the reactions the upgrade enqueued.
        assert_eq!(
            eval(
                &mut h,
                "var nameOf = f => { try { f(); return 'no' } catch (e) { return e.name } }; var log = []; \
                 var first = document.querySelector('x-early'), before = Object.getPrototypeOf(first) === HTMLElement.prototype; \
                 class Early extends HTMLElement { static observedAttributes = ['a']; \
                   constructor() { super(); log.push('new:' + (this instanceof Early) + ':' + this.getAttribute('a')); } \
                   connectedCallback() { log.push('connected:' + this.isConnected); } \
                   attributeChangedCallback(n, o, v, ns) { log.push(['attr', n, o, v, ns].map(String).join(':')); } } \
                 customElements.define('x-early', Early); \
                 [before, first === document.querySelector('x-early'), first instanceof Early, Object.getPrototypeOf(first) === Early.prototype, \
                  document.querySelectorAll('x-early')[1] instanceof Early, document.querySelector('x-other') instanceof Early, log.join(' ')].join()"
            ),
            "true,true,true,true,true,false,new:true:1 attr:a:null:1:null connected:true new:true:null connected:true"
        );
        // `new` and createElement make a custom element at once.
        assert_eq!(
            eval(
                &mut h,
                "log = []; var made = new Early(); var created = document.createElement('X-Early'); \
                 [made instanceof Early, made.localName, made.isConnected, made.ownerDocument === document, made.getAttributeNames().length, created instanceof Early, \
                  created !== made, created.localName, log.join(' '), nameOf(() => new HTMLElement()), nameOf(() => HTMLElement()), \
                  nameOf(() => new (class extends HTMLElement {})())].join()"
            ),
            "true,x-early,false,true,0,true,true,x-early,new:true:null new:true:null,TypeError,TypeError,TypeError"
        );
        // A detached element is not found by define(); upgrade() takes it
        // and its descendants.
        assert_eq!(
            eval(
                &mut h,
                "var loose = document.createElement('div'); loose.innerHTML = '<x-late></x-late>'; var late = loose.firstChild; \
                 var alone = document.createElement('x-late'); class Late extends HTMLElement {} customElements.define('x-late', Late); \
                 var a = [late instanceof Late, alone instanceof Late]; customElements.upgrade(loose); customElements.upgrade(alone); \
                 a.concat([late instanceof Late, alone instanceof Late, nameOf(() => customElements.upgrade(1)), nameOf(() => customElements.upgrade())]).join()"
            ),
            "false,false,true,true,TypeError,TypeError"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
        // A constructor that throws during an upgrade: reported, the
        // element stays an HTMLElement and is not tried again.
        assert_eq!(
            eval(
                &mut h,
                "var tries = 0; class Bad extends HTMLElement { constructor() { super(); tries++; throw new RangeError('bad constructor'); } } \
                 customElements.define('x-bad', Bad); var bad = document.querySelector('x-bad'); customElements.upgrade(bad); \
                 [tries, bad instanceof HTMLElement, document.querySelector('x-other') instanceof Bad].join()"
            ),
            "1,true,false"
        );
        let reported = lines(&mut h);
        assert!(reported.len() == 1 && reported[0].contains("RangeError") && reported[0].contains("bad constructor"), "{reported:?}");
        // createElement with it: reported, an HTMLUnknownElement of that name.
        assert_eq!(
            eval(&mut h, "var failed = document.createElement('x-bad'); [failed instanceof HTMLUnknownElement, failed instanceof Bad, failed.localName, tries].join()"),
            "true,false,x-bad,2"
        );
        assert_eq!(lines(&mut h).len(), 1);
        // What createElement refuses of a constructor's result; `new` takes it.
        assert_eq!(
            eval(
                &mut h,
                "class Attr extends HTMLElement { constructor() { super(); this.setAttribute('made', ''); } } customElements.define('x-attr', Attr); \
                 class Child extends HTMLElement { constructor() { super(); this.append('text'); } } customElements.define('x-child', Child); \
                 class Other extends HTMLElement { constructor() { super(); return document.createElement('div'); } } customElements.define('x-div', Other); \
                 class NotNode extends HTMLElement { constructor() { super(); return {}; } } customElements.define('x-object', NotNode); \
                 [document.createElement('x-attr') instanceof HTMLUnknownElement, document.createElement('x-child') instanceof HTMLUnknownElement, \
                  document.createElement('x-div') instanceof HTMLUnknownElement, document.createElement('x-object') instanceof HTMLUnknownElement, \
                  new Attr().hasAttribute('made'), new Child().textContent].join()"
            ),
            "true,true,true,true,true,text"
        );
        let reported = lines(&mut h);
        assert_eq!(reported.len(), 4, "{reported:?}");
        assert!(reported[0].contains("NotSupportedError") && reported[1].contains("NotSupportedError"), "{reported:?}");
        // super() twice in an upgrade, and a constructor returning another
        // object: the upgrade fails with a TypeError (the prototype its
        // super() gave the element stays, as the standard's steps leave it).
        assert_eq!(
            eval(
                &mut h,
                "var second = ''; class Twice extends HTMLElement { constructor() { super(); try { Reflect.construct(HTMLElement, [], Twice); } catch (e) { second = e.name; } } } \
                 customElements.define('x-twice', Twice); class Swap extends HTMLElement { constructor() { super(); return document.createElement('p'); } } \
                 customElements.define('x-other', Swap); \
                 var swapped = document.querySelector('x-other'); customElements.upgrade(swapped); \
                 [second, document.querySelector('x-twice') instanceof Twice, swapped instanceof Swap, swapped.localName].join()"
            ),
            "TypeError,true,true,x-other"
        );
        let reported = lines(&mut h);
        assert!(reported.len() == 1 && reported[0].contains("TypeError"), "{reported:?}");
        // A customized built-in of an element with no interface of its own
        // is reached through HTMLElement: the `is` value picks it.
        assert_eq!(
            eval(
                &mut h,
                "class Fancy extends HTMLElement {} customElements.define('fancy-section', Fancy, { extends: 'section' }); var s = document.querySelectorAll('section'); \
                 var fresh = new Fancy(); [s[0] instanceof Fancy, s[1] instanceof Fancy, fresh.localName, fresh instanceof Fancy, customElements.getName(Fancy), \
                  document.createElement('fancy-section') instanceof Fancy].join()"
            ),
            "true,false,section,true,fancy-section,false"
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// Custom element reactions from the tree: insertion, removal and
    /// every attribute write tell a custom element at the end of the
    /// operation; an element is upgraded when it becomes connected and
    /// when it is cloned; `:defined`.
    #[test]
    fn custom_elements_react_to_the_tree_and_their_attributes() {
        let mut h = host();
        h.lend_document(browser_dom::parse_html(b"<!DOCTYPE html><body><div id=host></div></body>"), false, Default::default());
        h.run_script(
            "var log = [], take = () => { var l = log.join(' '); log = []; return l; }; \
             class C extends HTMLElement { static observedAttributes = ['a', 'style', 'class', 'data-k', 'title']; \
               constructor() { super(); log.push('new'); } \
               connectedCallback() { log.push('connected:' + this.isConnected); } \
               disconnectedCallback() { log.push('disconnected:' + this.isConnected); } \
               attributeChangedCallback(n, o, v, ns) { log.push(['attr', n, o, v, ns].map(String).join(':')); } } \
             customElements.define('x-c', C); var host = document.getElementById('host');",
        );
        // Markup set on a connected element: upgraded in tree order,
        // before the setter returns. On a detached one: not until it is
        // connected.
        assert_eq!(
            eval(&mut h, "host.innerHTML = '<x-c a=1><x-c></x-c></x-c>'; var now = take(); [now, host.firstChild instanceof C, host.firstChild.firstChild instanceof C].join()"),
            "new attr:a:null:1:null connected:true new connected:true,true,true"
        );
        assert_eq!(
            eval(
                &mut h,
                "var loose = document.createElement('div'); loose.innerHTML = '<x-c></x-c>'; var a = [take(), loose.firstChild instanceof C]; \
                 host.append(loose); a.concat([take(), loose.firstChild instanceof C]).join()"
            ),
            ",false,new connected:true,true"
        );
        // Connected and disconnected, each at the end of its operation; a
        // move is one after the other, both run once it is in its new
        // place (so the first sees itself connected).
        assert_eq!(
            eval(
                &mut h,
                "var e = document.createElement('x-c'); var steps = [take()]; host.append(e); steps.push(take()); e.remove(); steps.push(take()); \
                 var d = document.createElement('div'); d.append(e); steps.push(take()); host.append(d); steps.push(take()); \
                 host.prepend(e); steps.push(take()); host.textContent = ''; steps.push(take()); steps.join('|')"
            ),
            "new|connected:true|disconnected:false||connected:true|disconnected:true connected:true|disconnected:false disconnected:false disconnected:false disconnected:false"
        );
        // Every way an attribute is written tells it, observed names only.
        assert_eq!(
            eval(
                &mut h,
                "var w = []; e.setAttribute('a', '1'); w.push(take()); e.setAttribute('a', '1'); w.push(take()); e.setAttribute('b', 'x'); e.id = 'q'; w.push(take()); \
                 e.removeAttribute('a'); w.push(take()); e.toggleAttribute('a'); w.push(take()); e.classList.add('k'); w.push(take()); e.className = 'z'; w.push(take()); \
                 e.dataset.k = 'v'; w.push(take()); delete e.dataset.k; w.push(take()); e.attributes.a.value = '9'; w.push(take()); \
                 e.setAttributeNode(document.createAttribute('title')); w.push(take()); e.removeAttributeNode(e.getAttributeNode('title')); w.push(take()); \
                 e.style.color = 'red'; var s = take(); w.push(s.startsWith('attr:style:null:color') && s.endsWith(':null')); w.join('|')"
            ),
            "attr:a:null:1:null|attr:a:1:1:null||attr:a:1:null:null|attr:a:null::null|attr:class:null:k:null|attr:class:k:z:null|attr:data-k:null:v:null|\
             attr:data-k:v:null:null|attr:a::9:null|attr:title:null::null|attr:title::null:null|true"
        );
        // A clone is upgraded when cloneNode returns, detached or not.
        assert_eq!(
            eval(&mut h, "var copy = e.cloneNode(true); var made = take(); [copy instanceof C, copy !== e, made.startsWith('new attr:'), made.includes('connected')].join()"),
            "true,true,true,false"
        );
        // :defined: not an element waiting for its definition, nor one
        // whose constructor failed.
        assert_eq!(
            eval(
                &mut h,
                "host.innerHTML = '<x-wait></x-wait><x-fail></x-fail><p></p>'; var kids = host.children; \
                 var before = [kids[0].matches(':defined'), kids[2].matches(':defined'), e.matches(':defined'), host.querySelectorAll(':defined').length]; \
                 customElements.define('x-wait', class extends HTMLElement {}); customElements.define('x-fail', class extends HTMLElement { constructor() { super(); throw new Error('no'); } }); \
                 before.concat([kids[0].matches(':defined'), kids[1].matches(':defined'), host.querySelectorAll(':defined').length, \
                   document.querySelector('x-wait:not(:defined)') === null]).join()"
            ),
            "false,true,true,1,true,false,2,true"
        );
        assert_eq!(lines(&mut h).len(), 1, "the failed constructor is reported");
        // An element becoming defined is a change the tab restyles for.
        let changes = h.take_dom_changes();
        assert!(
            changes.iter().any(|c| matches!(c, DomChange::Attr { name, .. } if name == browser_style::selector_impl::DEFINED_FEATURE)),
            "{changes:?}"
        );
        // What the parser appends after a definition exists is upgraded
        // when the document is next lent.
        let mut doc = h.reclaim_document();
        let body = doc.descendants(doc.root()).find(|&n| doc.element(n).is_some_and(|e| &*e.name.local == "body")).expect("body");
        let parsed = doc.create_html_element("x-c");
        doc.append_child(body, parsed);
        assert!(doc.has_logged_mutations(), "the tab is told there is something to deliver");
        h.lend_document(doc, true, Default::default());
        h.deliver_mutations();
        assert_eq!(eval(&mut h, "[take(), document.body.lastChild instanceof C].join()"), "new connected:true,true");
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// The `CSS` namespace: `escape` as WPT `css/cssom/escape.html` has
    /// it, `supports` as `css/css-conditional/js/CSS-supports-L3`, `-L4`
    /// and `-L5` have it.
    #[test]
    fn css_namespace_escapes_identifiers_and_answers_supports() {
        let mut h = host();
        assert_eq!(
            eval(
                &mut h,
                "var threw = f => { try { f(); return 'no' } catch (e) { return e instanceof TypeError } }; \
                 [typeof CSS, CSS.escape.length, CSS.supports.length, Object.prototype.toString.call(CSS), Object.keys(CSS).sort().join('+'), \
                  Object.getPrototypeOf(CSS) === Object.prototype, Object.keys(window).includes('CSS'), threw(() => CSS.escape()), threw(() => CSS.supports())].join()"
            ),
            "object,1,1,[object CSS],escape+supports,true,false,true,true"
        );
        assert_eq!(
            eval(
                &mut h,
                r#"var cases = [[true,'true'],[false,'false'],[null,'null'],[undefined,'undefined'],[123,'\\31 23'],['',''],
                   ['\0','\uFFFD'],['a\0','a\uFFFD'],['\0b','\uFFFDb'],['a\0b','a\uFFFDb'],['\uFFFD','\uFFFD'],['a\uFFFDb','a\uFFFDb'],
                   ['0a','\\30 a'],['5a','\\35 a'],['9a','\\39 a'],['a0b','a0b'],['a9b','a9b'],['-0a','-\\30 a'],['-9a','-\\39 a'],['--a','--a'],
                   ['\x01\x02\x1E\x1F','\\1 \\2 \\1e \\1f '],['\x80\x2D\x5F\xA9','\x80\x2D\x5F\xA9'],['\x7F\x80\x9F','\\7f \x80\x9F'],['\xA0\xA1\xA2','\xA0\xA1\xA2'],
                   ['a0123456789b','a0123456789b'],['abcdefghijklmnopqrstuvwxyz','abcdefghijklmnopqrstuvwxyz'],['ABCDEFGHIJKLMNOPQRSTUVWXYZ','ABCDEFGHIJKLMNOPQRSTUVWXYZ'],
                   ['hello\\world','hello\\\\world'],['hello\u1234world','hello\u1234world'],['-','\\-'],['\x20\x21\x78\x79','\\ \\!xy'],
                   ['\uD834\uDF06','\uD834\uDF06'],['\uDF06','\uDF06'],['\uD834','\uD834']];
                   cases.filter(c => CSS.escape(c[0]) !== c[1]).map(c => JSON.stringify(c[0]) + ' gave ' + JSON.stringify(CSS.escape(c[0]))).join(' ; ')"#
            ),
            ""
        );
        assert_eq!(
            eval(
                &mut h,
                r#"var one = [['(color: red)',true],['color: red',true],['(color: red) and (color: blue)',true],['not (foobar)',true],
                   ['color: something-pointless var(--foo)',true],['color: something-pointless(var(--foo))',true],['unknownproperty: blah',false],
                   ['unicode-range: U+0-7F',false],['unicode-range: inherit',false],['width: blah',false],['--foo: blah',true],
                   ['selector(div)',true],['selector(div, div)',false],['selector(::-webkit-unknown-pseudo-element)',false],['selector(::before)',true],
                   ['selector(div + .c)',true],['selector(div | .c)',false],['selector(:is(:foo))',false],['selector(:is(:foo, div))',false],
                   ['selector(:where(:foo))',false],['selector(:where(:foo, div))',false],['selector(:has(:foo))',false],['selector(:has(:foo, div))',false],
                   ['selector(:nth-child(2n + 3 of :foo))',false],['selector(:nth-last-child(2n + 3 of :foo))',false],
                   ['selector(:nth-child(2n + 3 of :foo, div))',false],['selector(:nth-last-child(2n + 3 of :foo, div))',false],
                   ['selector(:nth-child(2n 4))',false],['selector(:nth-last-child(2n 4))',false],
                   ['font-format(opentype)',true],['font-format(xyzzy)',false],['font-format(opentype, truetype)',false],["font-format('opentype')",false],
                   ['font-tech(features-opentype)',true],['font-tech(feature-opentype)',false],['font-tech(foobar)',false],
                   ['font-tech(features-opentype, color-COLRv0)',false],["font-tech('features-opentype')",false],
                   ['(display: grid) and (not (display: nonsense))',true],['(a: b) and (c: d) or (e: f)',false],['garbage',false],['',false]];
                   one.filter(c => CSS.supports(c[0]) !== c[1]).map(c => c[0]).join(' ; ')"#
            ),
            ""
        );
        assert_eq!(
            eval(
                &mut h,
                r#"var two = [['color','red',true],['unknownproperty','blah',false],['unicode-range','U+0-7F',false],['unicode-range','inherit',false],
                   ['width','blah',false],['--foo','blah',true],['COLOR','red',true],[' color','red',false],['color ','red',false],
                   ['width','5px !important',false],['width','5px; color: red',false],['width',' 5px ',true],['color','var(--x)',true],
                   ['color','var(--x); width: 1px',false],['width','',false],['margin','1px 2px',true],['width','inherit',true],['--foo','a;b',false]];
                   two.filter(c => CSS.supports(c[0], c[1]) !== c[2]).map(c => c[0] + ':' + c[1]).join(' ; ')"#
            ),
            ""
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
    }

    /// `crypto.getRandomValues` and `randomUUID` as WPT
    /// `WebCryptoAPI/getRandomValues.any.js` and `randomUUID.https.any.js`
    /// have them; `randomUUID` only in a secure context.
    #[test]
    fn crypto_fills_integer_arrays_and_makes_uuids() {
        let mut h = host();
        assert_eq!(
            eval(
                &mut h,
                "var nameOf = f => { try { f(); return 'no' } catch (e) { return e.name } }; \
                 [typeof crypto, crypto instanceof Crypto, Object.prototype.toString.call(crypto), crypto === self.crypto, Object.keys(Crypto.prototype).sort().join('+'), \
                  crypto.getRandomValues.length, crypto.randomUUID.length, nameOf(() => new Crypto()), nameOf(() => crypto.getRandomValues.call({}, new Uint8Array(1))), \
                  nameOf(() => crypto.randomUUID.call({})), nameOf(() => crypto.getRandomValues())].join()"
            ),
            "object,true,[object Crypto],true,getRandomValues+randomUUID,1,0,TypeError,TypeError,TypeError,TypeError"
        );
        assert_eq!(
            eval(
                &mut h,
                "var bad = []; \
                 for (var T of [Int8Array, Int16Array, Int32Array, BigInt64Array, Uint8Array, Uint8ClampedArray, Uint16Array, Uint32Array, BigUint64Array]) { \
                   var a = new T(8); var r = crypto.getRandomValues(a); if (r !== a || r.constructor !== T) bad.push(T.name + ' returned'); \
                   var q = nameOf(() => crypto.getRandomValues(new T(65536 / T.BYTES_PER_ELEMENT + 1))); if (q !== 'QuotaExceededError') bad.push(T.name + ' quota ' + q); \
                   if (nameOf(() => crypto.getRandomValues(new T(65536 / T.BYTES_PER_ELEMENT))) !== 'no') bad.push(T.name + ' at the quota'); \
                   if (crypto.getRandomValues(new T(0)).length !== 0) bad.push(T.name + ' empty'); \
                   var Sub = class extends T {}; if (nameOf(() => crypto.getRandomValues(new Sub(256))) !== 'no') bad.push(T.name + ' subclass'); \
                 } \
                 var floats = [Float32Array, Float64Array]; if (typeof Float16Array === 'function') floats.push(Float16Array); \
                 for (var F of floats) for (var n of [6, 65536]) { var m = nameOf(() => crypto.getRandomValues(new F(n))); if (m !== 'TypeMismatchError') bad.push(F.name + ' ' + m); } \
                 for (var n of [6, 65537]) { var m = nameOf(() => crypto.getRandomValues(new DataView(new ArrayBuffer(n)))); if (m !== 'TypeMismatchError') bad.push('DataView ' + m); } \
                 for (var v of [{}, [1, 2], 1, 'x', null, undefined, new ArrayBuffer(8)]) { var m = nameOf(() => crypto.getRandomValues(v)); if (m !== 'TypeError') bad.push(String(v) + ' ' + m); } \
                 var big = new Uint8Array(1024); crypto.getRandomValues(big); if (!big.some(x => x !== 0)) bad.push('not filled'); \
                 var whole = new Uint8Array(64); crypto.getRandomValues(whole.subarray(16, 32)); \
                 if (!whole.slice(0, 16).every(x => x === 0) || !whole.slice(32).every(x => x === 0) || !whole.slice(16, 32).some(x => x !== 0)) bad.push('the view only'); \
                 var wide = new Uint32Array(64); crypto.getRandomValues(wide); if (!wide.some(x => x > 0xFFFFFF)) bad.push('every byte of an element'); \
                 bad.join(' ; ')"
            ),
            ""
        );
        assert_eq!(
            eval(
                &mut h,
                "var seen = new Set(), wrong = []; \
                 for (var i = 0; i < 256; i++) { var u = crypto.randomUUID(); \
                   if (!/^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$/.test(u)) wrong.push('format ' + u); \
                   if ((parseInt(u.split('-')[2].slice(0, 2), 16) & 0xF0) !== 0x40) wrong.push('version ' + u); \
                   if ((parseInt(u.split('-')[3].slice(0, 2), 16) & 0xC0) !== 0x80) wrong.push('variant ' + u); \
                   if (seen.has(u)) wrong.push('again ' + u); seen.add(u); } \
                 wrong.join(' ; ')"
            ),
            ""
        );
        assert_eq!(lines(&mut h), Vec::<String>::new());
        // Plain http is not a secure context: no `randomUUID`.
        let mut plain = ScriptHost::new(Some(Url::parse("http://example.test/").expect("url")), "browser/test").expect("script host");
        assert_eq!(
            eval(&mut plain, "[typeof crypto.randomUUID, 'randomUUID' in crypto, crypto.getRandomValues(new Uint8Array(4)).length].join()"),
            "undefined,false,4"
        );
        let mut local = ScriptHost::new(Some(Url::parse("http://localhost:8080/").expect("url")), "browser/test").expect("script host");
        assert_eq!(eval(&mut local, "typeof crypto.randomUUID"), "function");
    }
}
