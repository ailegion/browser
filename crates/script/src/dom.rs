//! DOM bindings: `Node`, `Element`, `Text`, `Document` and friends over
//! the arena in `browser_dom` (Phase 3 item 3.2).
//!
//! Scripts never own the document. The tab lends it to the host around
//! every call that runs script (`ScriptHost::lend_document`,
//! `reclaim_document`): the `Document` is moved into `Dom`, read and
//! written there through the bindings, and moved back after. Moving a
//! document is moving a slotmap handle, so lending costs nothing, and no
//! borrowed reference ever has to live inside Boa, which would need
//! unsafe code. Outside a lend `Dom` holds an empty document.
//!
//! Wrappers: one `JsObject` per node, made on first access with the
//! prototype its kind calls for and cached in `Dom::wrappers`, so
//! `a.parentNode === a.parentNode`. The map holds its objects strongly
//! (boa_gc treats a handle held outside the heap as a root); a wrapper
//! lives until its node is removed or the document goes away, which is
//! recorded as an open item (a weak map would free wrappers earlier). A
//! `NodeId` whose node has been freed reads as a detached, empty node.
//!
//! Classes are registered through `boa_engine::class::Class` so that
//! `instanceof` and the prototype chain work (`HTMLElement` → `Element`
//! → `Node`, `Text` → `CharacterData` → `Node`, `Document` → `Node`);
//! their constructors throw, as in browsers.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use boa_engine::class::{Class, ClassBuilder};
use boa_engine::object::ObjectInitializer;
use boa_engine::object::builtins::{JsArray, JsProxy};
use boa_engine::property::Attribute;
use boa_engine::{
    Context, JsArgs, JsData, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, js_string,
};
use boa_gc::{Finalize, Trace};
use browser_dom::{Document, NodeId, NodeKind, TreeMutation};
use browser_style::{ElementStates, SiblingGap, sibling_gap};
use browser_style::selector_impl::{Selectors, element_matches, parse_selector_list, query_selector};

use crate::{
    DOC_CHARSET, DOC_COMPAT_MODE, DOC_DOMAIN, DOC_READY_STATE, DOC_TITLE, DOC_URL, document_get, document_set_domain,
    document_set_title, getter, js_str, setter,
};

/// The document scripts see and the wrappers made for its nodes.
#[derive(Default)]
pub(crate) struct Dom {
    /// The document while it is lent; an empty one otherwise.
    pub(crate) doc: Document,
    wrappers: HashMap<NodeId, JsObject>,
    /// The wrapper of the document node, which is the `document` global.
    document: Option<JsObject>,
    /// A script changed the connected tree since the tab last asked.
    pub(crate) mutated: bool,
    /// What it changed, since the tab last took them.
    pub(crate) changes: Vec<DomChange>,
    /// The parser is still building the document: nodes it may hold open
    /// must stay in the arena, so nothing is freed while this is set.
    parsing: bool,
    /// The tab's interaction state, so `:hover`, `:focus` and friends
    /// match in `querySelector` as they do in the cascade.
    pub(crate) states: ElementStates,
    /// Selector lists already parsed, by their text: pages query the
    /// same selectors over and over.
    selectors: HashMap<String, Selectors>,
    /// Bumped on every change to the arena, connected or not: live
    /// collections recompute their members when it moved, and a layout
    /// a script forced is current only for the generation it ran at.
    pub(crate) generation: u64,
    /// One `classList` and one `dataset` object per element, as the
    /// specification requires (`el.classList === el.classList`).
    token_lists: HashMap<NodeId, JsObject>,
    /// The token lists over other attributes (`relList`, `sandbox`, ...).
    attr_token_lists: HashMap<(NodeId, &'static str), JsObject>,
    datasets: HashMap<NodeId, JsObject>,
    /// Event listeners and handlers (`events.rs`).
    pub(crate) events: crate::events::Events,
    /// The mouse buttons held, as the tab last reported them, so
    /// `setPointerCapture` knows the pointer is active.
    pub(crate) pointer_buttons: u16,
    /// The element a script asked to capture the mouse, until the tab
    /// processes it (`events.rs`, pointer capture).
    pub(crate) pointer_capture: Option<NodeId>,
    /// The layout machinery and the viewport, lent with the document
    /// (`view.rs`).
    pub(crate) view: Option<crate::view::View>,
    /// Event targets that are neither nodes nor `window`, by the id
    /// their `PlainTarget` carries: `MediaQueryList`s and
    /// `visualViewport`, held so the tab can fire at them.
    pub(crate) plain_objects: HashMap<u64, JsObject>,
    pub(crate) media_lists: Vec<crate::view::MediaList>,
    /// The id of `visualViewport`'s target.
    pub(crate) visual_viewport: Option<u64>,
    /// One `element.style` object per element (`cssom.rs`).
    pub(crate) styles: HashMap<NodeId, JsObject>,
    /// The private key a declaration proxy answers with its target.
    pub(crate) style_key: Option<boa_engine::JsSymbol>,
    /// `Reflect`'s functions as the realm made them (the window's named
    /// properties object falls back on them).
    reflect: Option<ReflectFns>,
    /// The window's named objects by name, as of a generation: built once
    /// after a change, so a global lookup that misses costs no tree walk.
    named: Option<(u64, HashMap<String, Vec<NodeId>>)>,
    /// Subtrees a script removed while a `MutationObserver` watched: kept
    /// in the arena until their records are made (a record names its
    /// removed nodes), then freed unless a wrapper holds them
    /// (`free_unreferenced`).
    pending_free: Vec<NodeId>,
    /// The forms' submission and reset flags (`forms.rs`).
    pub(crate) forms: crate::forms::FormFlags,
    /// The `Attr` objects scripts hold for attributes that are on an
    /// element, and one `attributes` map per element (`attrs.rs`).
    pub(crate) attr_nodes: HashMap<NodeId, Vec<JsObject>>,
    pub(crate) attr_maps: HashMap<NodeId, JsObject>,
    /// The private key an `attributes` proxy answers with its target.
    pub(crate) attr_key: Option<boa_engine::JsSymbol>,
    /// Attribute changes of custom elements not yet turned into
    /// `attributeChangedCallback` reactions (`custom.rs`).
    pub(crate) attr_reactions: Vec<AttrReaction>,
    /// Elements whose `nonce` a script set: the value `nonce` reads, until
    /// the attribute changes (`reflect.rs`).
    pub(crate) nonces: HashMap<NodeId, String>,
    /// Elements whose `click()` is under way: a `click()` inside it does
    /// nothing.
    pub(crate) clicking: std::collections::HashSet<NodeId>,
    /// The classic `<script>` element being run (`document.currentScript`).
    pub(crate) current_script: Option<NodeId>,
    /// The private key a collection proxy answers with its target.
    pub(crate) collection_key: Option<boa_engine::JsSymbol>,
    /// The prototypes of `HTMLFormControlsCollection`,
    /// `HTMLOptionsCollection` and `RadioNodeList`.
    collection_protos: Option<[JsObject; 3]>,
    /// `HTMLOptionsCollection`'s indexed setter, called with the select,
    /// the index and the value (`members.rs`).
    pub(crate) option_setter: Option<JsObject>,
    /// The proxies scripts see `form` and `select` elements through
    /// (their indexed and named properties), each with its node: the
    /// wrapper of such an element is the proxy, and a member called on
    /// it finds the node here (`node_in`).
    exotic: Vec<(JsObject, NodeId)>,
    /// Each form's supported property names as of a generation.
    form_names: HashMap<NodeId, (u64, std::collections::HashSet<String>)>,
    /// The style sheet objects' state (`sheets.rs`).
    pub(crate) css: crate::sheets::CssState,
    /// One `DOMImplementation` per document (`None` the page's).
    pub(crate) implementations: HashMap<Option<NodeId>, JsObject>,
    /// A document's element lists (`platform.rs`), by document node and
    /// list number.
    pub(crate) document_lists: HashMap<(NodeId, u8), JsObject>,
}

/// The node `o` is the wrapper of: the wrapper itself, or the proxy a
/// form or select is seen through.
pub(crate) fn node_in(o: &JsObject, dom: &Dom) -> Option<DomNode> {
    if let Some(d) = o.downcast_ref::<DomNode>() {
        return Some(d.clone());
    }
    dom.exotic.iter().find(|(proxy, _)| JsObject::equals(proxy, o)).map(|(_, id)| DomNode { id: Some(*id) })
}

/// `node_in` with the document borrowed for the lookup: not for use
/// while it is borrowed for writing.
pub(crate) fn node_of(o: &JsObject, context: &mut Context) -> Option<DomNode> {
    if let Some(d) = o.downcast_ref::<DomNode>() {
        return Some(d.clone());
    }
    let shared = dom(context).ok()?;
    let dom = shared.borrow();
    node_in(o, &dom)
}

/// An attribute of a custom element was set, changed or removed: the
/// local name, the value before and after, the namespace.
pub(crate) struct AttrReaction {
    pub(crate) element: NodeId,
    pub(crate) local: String,
    pub(crate) old: Option<String>,
    pub(crate) new: Option<String>,
    pub(crate) namespace: Option<String>,
}

/// How many parsed selector lists are kept before the cache is emptied.
const SELECTOR_CACHE_LIMIT: usize = 512;

/// How many changes the log holds before it collapses into one tree
/// change.
const CHANGE_LOG_LIMIT: usize = 4096;

/// One change a script made to the connected tree, for the tab's and the
/// view's targeted restyle ("Working sites first" 6i). `generation` is the
/// arena generation the change produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomChange {
    /// An attribute was set, changed or removed; `old` is its value before.
    Attr { element: NodeId, name: String, old: Option<String>, generation: u64 },
    /// `parent`'s children changed: nodes removed, the `inserted` ones
    /// placed (new or moved here, fragments already unpacked), or the text
    /// of a child text node changed. `removed` is where the elements taken
    /// out were (one empty gap when every child was replaced).
    Children { parent: NodeId, inserted: Vec<NodeId>, removed: Vec<SiblingGap>, generation: u64 },
    /// Any other change to the tree.
    Tree { generation: u64 },
    /// `parent`'s children changed and a `<style>`, `<link>` or `<base>`
    /// came or went with them: the sheets change (the whole document is
    /// restyled), and the boxes there are built again.
    Sheets { parent: NodeId, generation: u64 },
    /// An `<img>`'s current image request or its dimension attribute
    /// source changed ("Working sites first" 6m): its style (the
    /// `width`/`height` hints) and its box are computed again.
    Image { element: NodeId, generation: u64 },
    /// A form control's value, checkedness or selectedness changed
    /// ("Working sites first" line 8): `:checked` may match differently
    /// and its box shows something else.
    Control { element: NodeId, generation: u64 },
}

/// The parsed form of `text` from the cache, parsing it once. `None` if
/// it is not a valid selector list.
fn cached_selector<'a>(cache: &'a mut HashMap<String, Selectors>, text: &str) -> Option<&'a Selectors> {
    if !cache.contains_key(text) {
        let list = parse_selector_list(text)?;
        if cache.len() >= SELECTOR_CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(text.to_owned(), list);
    }
    cache.get(text)
}

pub(crate) type SharedDom = Rc<RefCell<Dom>>;

impl Dom {
    pub(crate) fn lend(&mut self, doc: Document, parsing: bool, states: ElementStates) {
        // The parser or the tab may have changed it while it was away:
        // what was cached by generation is stale.
        self.generation += 1;
        self.doc = doc;
        self.parsing = parsing;
        self.states = states;
        // What the parser's insertions queued for the controls is settled
        // before a script reads them.
        self.doc.settle_forms();
    }


    pub(crate) fn reclaim(&mut self) -> Document {
        std::mem::take(&mut self.doc)
    }

    pub(crate) fn take_mutated(&mut self) -> bool {
        std::mem::take(&mut self.mutated)
    }

    /// A script set, changed or removed attribute `name` of the connected
    /// element `element`, which had the value `old`.
    pub(crate) fn note_attr(&mut self, element: NodeId, name: &str, old: Option<String>) {
        self.mutated = true;
        if self.changes.len() >= CHANGE_LOG_LIMIT {
            self.note_tree();
            return;
        }
        self.changes.push(DomChange::Attr {
            element,
            name: name.to_owned(),
            old,
            generation: self.generation,
        });
    }

    /// A script changed the children of `parent` (which is connected):
    /// removed some, placed `inserted`, or changed a child's text;
    /// `removed` as in `DomChange::Children`.
    pub(crate) fn note_children(&mut self, parent: NodeId, inserted: Vec<NodeId>, removed: Vec<SiblingGap>) {
        self.mutated = true;
        if self.changes.len() >= CHANGE_LOG_LIMIT {
            self.note_tree();
            return;
        }
        self.changes.push(DomChange::Children {
            parent,
            inserted,
            removed,
            generation: self.generation,
        });
    }

    /// A script changed the children of the connected `parent`, taking a
    /// `<style>`, `<link>` or `<base>` with them (or bringing one).
    pub(crate) fn note_sheet_children(&mut self, parent: NodeId) {
        self.mutated = true;
        if self.changes.len() >= CHANGE_LOG_LIMIT {
            self.note_tree();
            return;
        }
        self.changes.push(DomChange::Sheets {
            parent,
            generation: self.generation,
        });
    }

    /// A script changed the connected tree in a way not described more
    /// closely. Past the log's limit the whole log becomes one such change
    /// (a full restyle is cheaper then).
    pub(crate) fn note_tree(&mut self) {
        self.mutated = true;
        if self.changes.len() >= CHANGE_LOG_LIMIT {
            self.changes.clear();
        }
        self.changes.push(DomChange::Tree { generation: self.generation });
    }

    /// The image algorithms changed what an `<img>` shows or its
    /// dimension attribute source (`Document::images_changed`).
    pub(crate) fn note_images_changed(&mut self) {
        let changed = std::mem::take(&mut self.doc.images_changed);
        for element in changed {
            if !self.doc.contains(element) || !self.doc.is_connected(element) {
                continue;
            }
            self.mutated = true;
            self.generation += 1;
            if self.changes.len() >= CHANGE_LOG_LIMIT {
                self.note_tree();
                continue;
            }
            self.changes.push(DomChange::Image {
                element,
                generation: self.generation,
            });
        }
    }

    /// Settle what tree changes queued for the form controls, and turn the
    /// controls whose state changed into changes for the tab.
    pub(crate) fn note_controls_changed(&mut self) {
        self.doc.settle_forms();
        let changed = self.doc.take_controls_changed();
        for element in changed {
            if !self.doc.is_connected(element) {
                continue;
            }
            self.mutated = true;
            self.generation += 1;
            if self.changes.len() >= CHANGE_LOG_LIMIT {
                self.note_tree();
                continue;
            }
            self.changes.push(DomChange::Control {
                element,
                generation: self.generation,
            });
        }
    }

    pub(crate) fn take_changes(&mut self) -> Vec<DomChange> {
        std::mem::take(&mut self.changes)
    }

    /// Detach `id`, and free its subtree when nothing can reach it any
    /// more: no wrapper names a node in it and the parser is not running
    /// (its open elements may be in there). A subtree a script holds
    /// stays, detached, as a browser keeps a node a reference points at.
    fn discard(&mut self, id: NodeId) {
        self.doc.detach(id);
        if self.doc.mutations_observed() {
            self.pending_free.push(id);
            return;
        }
        if self.parsing || self.wrappers.contains_key(&id) {
            return;
        }
        if self.doc.descendants(id).any(|d| self.wrappers.contains_key(&d)) {
            return;
        }
        self.doc.remove_subtree(id);
    }

    /// Free the removed subtrees no record's reader holds (see
    /// `pending_free`); one that was put back in a tree stays.
    pub(crate) fn free_unreferenced(&mut self) {
        for id in std::mem::take(&mut self.pending_free) {
            if !self.doc.contains(id) || self.doc.parent(id).is_some() {
                continue;
            }
            if self.parsing || self.wrappers.contains_key(&id) {
                continue;
            }
            if self.doc.descendants(id).any(|d| self.wrappers.contains_key(&d)) {
                continue;
            }
            // Freed without a record: nobody observes a detached subtree
            // nothing refers to.
            self.doc.suppress_mutations();
            self.doc.remove_subtree(id);
            self.doc.resume_mutations();
        }
    }

    /// An attribute of `element` was set, changed or removed (connected
    /// or not): the record a `MutationObserver` gets. `name` is the local
    /// name.
    pub(crate) fn record_attr(&mut self, element: NodeId, name: &str, namespace: Option<&str>, old: Option<String>) {
        // An `Attr` a script holds for an attribute that went away keeps
        // the value it had and has no element any more.
        if self.attr_nodes.contains_key(&element) {
            crate::attrs::attribute_changed(self, element, name, old.as_deref());
        }
        if name == "nonce" {
            self.nonces.remove(&element);
        }
        // A link whose `disabled` attribute went away is enabled from
        // here on, whatever its title.
        if name == "disabled"
            && namespace.is_none()
            && old.is_some()
            && self.doc.element(element).is_some_and(|e| e.is_html() && &**e.local_name() == "link" && e.attr("disabled").is_none())
        {
            crate::sheets::link_enabled(self, element);
        }
        // A `<script>` given a `src` it did not have may run now.
        if name == "src" && old.is_none() {
            self.doc.note_script_candidate(element);
        }
        // A custom element hears of it (DOM's "handle attribute changes").
        if self.doc.custom_elements_watched()
            && self.doc.contains(element)
            && self.doc.custom_element_state(element) == browser_dom::custom::CustomElementState::Custom
        {
            let new = self.doc.element(element).and_then(|e| e.attr_ns(namespace.unwrap_or(""), name)).map(str::to_owned);
            self.attr_reactions.push(AttrReaction {
                element,
                local: name.to_owned(),
                old: old.clone(),
                new,
                namespace: namespace.map(str::to_owned),
            });
        }
        if self.doc.mutations_observed() {
            self.doc.log_mutation(browser_dom::TreeMutation::Attribute {
                element,
                name: name.to_owned(),
                namespace: namespace.map(str::to_owned),
                old,
            });
        }
    }
}

/// The node a value is the wrapper of, if it is one and the node exists
/// (the document node for `document`).
pub(crate) fn node_id_of(value: &JsValue, context: &mut Context) -> JsResult<Option<NodeId>> {
    let Some(object) = value.as_object() else { return Ok(None) };
    let shared = dom(context)?;
    let dom = shared.borrow();
    Ok(node_in(&object, &dom).and_then(|node| node.resolve(&dom.doc)))
}

/// A static `NodeList` of these nodes.
pub(crate) fn static_node_list(ids: Vec<NodeId>, context: &mut Context) -> JsResult<JsValue> {
    collection_proxy(CollectionKind::Static(ids), context)
}

/// `XMLHttpRequest.send(document)`: the document's serialization and
/// whether it is an HTML document; `None` when the object is not the
/// document.
pub(crate) fn serialize_document_argument(object: &JsObject, context: &mut Context) -> Option<(String, bool)> {
    // The document's wrapper is never a proxy.
    let is_document = object.downcast_ref::<DomNode>().is_some_and(|d| d.id.is_none());
    if !is_document {
        return None;
    }
    let shared = dom(context).ok()?;
    let dom = shared.borrow();
    Some((dom.doc.serialize_html(dom.doc.root(), false), true))
}

/// `HTMLImageElement.currentSrc`: the current request's current URL
/// (HTML §4.8.3).
fn current_src(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let node = this_node(this, context)?;
    let shared = dom(context)?;
    let dom = shared.borrow();
    let Some(id) = node.resolve(&dom.doc).filter(|&id| dom.doc.is_html_img(id)) else {
        return Err(illegal_invocation());
    };
    Ok(js_str(&browser_style::responsive::current_src(&dom.doc, id)).into())
}

/// The image algorithms' environment from the lent view: the viewport
/// and device pixel ratio, the images already decoded (the list of
/// available images), and the concrete widths of laid-out images.
fn with_image_env<R>(dom: &mut Dom, f: impl FnOnce(&mut Document, &browser_style::responsive::ImageEnv<'_>) -> R) -> R {
    let Dom { doc, view, parsing, .. } = dom;
    // While parsing, the lent layout is the document's before.
    let parsing = *parsing;
    let (viewport, images, layout) = match view {
        Some(v) => (
            browser_style::Viewport {
                width: v.viewport.0,
                height: v.viewport.1,
                scale_factor: v.scale,
                prefers_dark: false,
            },
            Some(&v.images),
            v.layout.as_ref().filter(|_| !parsing),
        ),
        None => (browser_style::Viewport::default(), None, None),
    };
    let available = |u: &url::Url| images.is_some_and(|m| m.0.contains_key(u));
    // One walk of the tree for every image the run asks about.
    let auto: Vec<NodeId> = match layout {
        Some(_) => doc.images_with_data().into_iter().filter(|&i| browser_style::responsive::allows_auto_sizes(doc, i)).collect(),
        None => Vec::new(),
    };
    let widths: std::cell::RefCell<Option<HashMap<NodeId, f32>>> = std::cell::RefCell::new(None);
    let rendered = |n: NodeId| {
        let layout = layout?;
        let mut cache = widths.borrow_mut();
        let map = cache.get_or_insert_with(|| layout.content_widths(&auto));
        if !map.contains_key(&n) && !auto.contains(&n) {
            return layout.content_widths(&[n]).get(&n).copied();
        }
        map.get(&n).copied()
    };
    let env = browser_style::responsive::ImageEnv {
        viewport: &viewport,
        available: &available,
        rendered_width: &rendered,
    };
    f(doc, &env)
}

/// After a DOM call ("Working sites first" 6m): every `<img>` created or
/// mutated in a way relevant to it runs the first half of "update the
/// image data" now and queues the rest as a microtask (HTML §4.8.4.3.5
/// step 9), so a later run in the same task supersedes it and promise
/// callbacks queued after the change see its result.
pub(crate) fn flush_images(context: &mut Context) {
    let Ok(shared) = dom(context) else { return };
    let jobs = {
        let mut guard = shared.borrow_mut();
        let dom = &mut *guard;
        let jobs = with_image_env(dom, browser_style::responsive::run_image_mutations);
        dom.note_images_changed();
        // The form controls' share of the same call: a select whose options
        // changed, a radio group a checked radio joined.
        dom.note_controls_changed();
        jobs
    };
    for (img, generation) in jobs {
        context.enqueue_job(boa_engine::job::Job::PromiseJob(boa_engine::job::PromiseJob::new(move |ctx| {
            if let Ok(shared) = dom(ctx) {
                let mut guard = shared.borrow_mut();
                let dom = &mut *guard;
                with_image_env(dom, |doc, env| browser_style::responsive::update_image_data_rest(doc, img, generation, env));
                dom.note_images_changed();
            }
            Ok(JsValue::undefined())
        })));
    }
}

/// An error with a `DOMException` name (`NotFoundError`,
/// `HierarchyRequestError`, ...). Boa has no `DOMException` class; this is
/// an `Error` whose `name` is set, which is what code checks.
pub(crate) fn dom_exception(name: &str, message: &str, context: &mut Context) -> boa_engine::JsError {
    if let Some(exception) = crate::errors::new_dom_exception(name, message, context) {
        return boa_engine::JsError::from_opaque(exception.into());
    }
    let error = JsNativeError::error().with_message(message.to_owned()).into_opaque(context);
    let _ = error.set(js_string!("name"), js_str(name), false, context);
    boa_engine::JsError::from_opaque(error.into())
}

pub(crate) fn dom(context: &mut Context) -> JsResult<SharedDom> {
    context
        .get_data::<SharedDom>()
        .cloned()
        .ok_or_else(|| JsNativeError::error().with_message("no document").into())
}

/// The `document` object.
pub(crate) fn document_object(context: &mut Context) -> JsResult<JsObject> {
    dom(context)?
        .borrow()
        .document
        .clone()
        .ok_or_else(|| JsNativeError::error().with_message("no document").into())
}

/// What a wrapper stands for: the document node (whatever the lent
/// document's root is) or one node of it.
#[derive(Debug, Clone, Trace, Finalize, JsData)]
pub(crate) struct DomNode {
    #[unsafe_ignore_trace]
    pub(crate) id: Option<NodeId>,
}

impl DomNode {
    /// The node in the lent document, if it still exists.
    fn resolve(&self, doc: &Document) -> Option<NodeId> {
        match self.id {
            None => Some(doc.root()),
            Some(id) => doc.contains(id).then_some(id),
        }
    }
}

const ATTR: Attribute = Attribute::ENUMERABLE.union(Attribute::CONFIGURABLE);

pub(crate) fn illegal_invocation() -> boa_engine::JsError {
    JsNativeError::typ().with_message("Illegal invocation").into()
}

fn this_node(this: &JsValue, context: &mut Context) -> JsResult<DomNode> {
    this.as_object().and_then(|o| node_of(&o, context)).ok_or_else(illegal_invocation)
}

/// The node argument at `index`, before the document is borrowed.
fn arg_node(args: &[JsValue], index: usize, context: &mut Context) -> Option<DomNode> {
    args.get(index).and_then(JsValue::as_object).and_then(|o| node_of(&o, context))
}

/// The node argument at `index`, with the document in hand.
fn arg_node_in(args: &[JsValue], index: usize, dom: &Dom) -> Option<DomNode> {
    args.get(index).and_then(JsValue::as_object).and_then(|o| node_in(&o, dom))
}

// ----- classes -----

macro_rules! dom_class {
    ($t:ident, $name:literal, $init:expr) => {
        #[derive(Debug, Trace, Finalize, JsData)]
        struct $t;

        impl Class for $t {
            const NAME: &'static str = $name;

            fn init(class: &mut ClassBuilder<'_>) -> JsResult<()> {
                let init: fn(&mut ClassBuilder<'_>) -> JsResult<()> = $init;
                init(class)
            }

            fn data_constructor(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<Self> {
                Err(JsNativeError::typ().with_message("Illegal constructor").into())
            }
        }
    };
}

dom_class!(NodeClass, "Node", init_node);
dom_class!(ElementClass, "Element", init_element);
#[derive(Debug, Trace, Finalize, JsData)]
struct HtmlElementClass;

impl Class for HtmlElementClass {
    const NAME: &'static str = "HTMLElement";

    fn init(class: &mut ClassBuilder<'_>) -> JsResult<()> {
        crate::view::add_html_element_geometry(class);
        Ok(())
    }

    fn data_constructor(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<Self> {
        Err(JsNativeError::typ().with_message("Illegal constructor").into())
    }

    /// HTML's element constructor steps: `new` on a custom element's
    /// constructor, and its `super()` during an upgrade (`custom.rs`).
    fn construct(new_target: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsObject> {
        crate::custom::html_element_constructor(new_target, context)
    }
}

/// `HTMLElement`'s interface prototype object and its interface object.
pub(crate) fn html_element_interface(context: &mut Context) -> JsResult<(JsObject, JsObject)> {
    context
        .get_global_class::<HtmlElementClass>()
        .map(|c| (c.prototype(), c.constructor()))
        .ok_or_else(|| JsNativeError::typ().with_message("HTMLElement is not registered").into())
}

/// The interface prototype objects of `Node`, `Element` and `Document`.
pub(crate) fn node_element_document_prototypes(context: &mut Context) -> JsResult<(JsObject, JsObject, JsObject)> {
    Ok((prototype_of::<NodeClass>(context)?, prototype_of::<ElementClass>(context)?, prototype_of::<DocumentClass>(context)?))
}

/// Set (`Some`) or remove (`None`) the attribute of `element` with that
/// namespace (empty for none) and local name, as an `Attr` or the
/// `attributes` map does it: nothing is validated or lowercased, an
/// attribute that is there keeps its place, and what follows an attribute
/// change follows (the element's own reactions, the mutation record, the
/// tab's restyle). The value before.
pub(crate) fn write_attribute(dom: &mut Dom, element: NodeId, namespace: &str, prefix: Option<&str>, local: &str, value: Option<&str>) -> Option<String> {
    use html5ever::{Attribute as Attr, LocalName, Namespace, Prefix, QualName};
    dom.generation += 1;
    let e = dom.doc.get_mut(element).as_element_mut()?;
    let old = e.attr_ns(namespace, local).map(str::to_owned);
    match value {
        Some(value) => {
            let name = QualName::new(prefix.map(Prefix::from), Namespace::from(namespace), LocalName::from(local));
            match e.attrs.iter_mut().find(|a| *a.name.ns == *namespace && *a.name.local == *local) {
                Some(a) => {
                    a.name = name;
                    a.value = value.into();
                }
                None => e.attrs.push(Attr { name, value: value.into() }),
            }
        }
        None if old.is_none() => return None,
        None => e.remove_attr_ns(namespace, local),
    }
    if namespace.is_empty() {
        let name = local.to_ascii_lowercase();
        dom.doc.note_image_attribute(element, &name);
        dom.doc.note_media_attribute(element, &name);
        dom.doc.note_form_attribute(element, &name, old.as_deref());
        if matches!(name.as_str(), "name" | "content") {
            dom.doc.meta_referrer(element);
        }
        dom.doc.note_base_attribute(element, &name);
        if name == "style" {
            dom.doc.note_style_attribute(element);
        }
        dom.doc.note_link_attribute(element, &name);
    }
    dom.record_attr(element, local, (!namespace.is_empty()).then_some(namespace), old.clone());
    if dom.doc.is_connected(element) {
        dom.note_attr(element, &local.to_ascii_lowercase(), old.clone());
    }
    old
}

/// The wrapper of a node that has none yet, with the prototype given (a
/// custom element's constructor's, `HTMLUnknownElement`'s for one whose
/// constructor failed).
pub(crate) fn wrap_with(id: NodeId, prototype: JsObject, context: &mut Context) -> JsResult<JsObject> {
    let object = JsObject::from_proto_and_data(prototype, DomNode { id: Some(id) });
    dom(context)?.borrow_mut().wrappers.insert(id, object.clone());
    Ok(object)
}
// The `img` interface ("Working sites first" 6m: `currentSrc`; its other
// members are Phase 5's DOM bindings).
dom_class!(HtmlImageElementClass, "HTMLImageElement", |class| {
    let get = NativeFunction::from_fn_ptr(current_src);
    let get = getter(class.context(), "currentSrc", get);
    class.accessor(js_string!("currentSrc"), Some(get), None, ATTR);
    Ok(())
});
dom_class!(CharacterDataClass, "CharacterData", init_character_data);
dom_class!(TextClass, "Text", |_| Ok(()));
dom_class!(CommentClass, "Comment", |_| Ok(()));
dom_class!(DocumentClass, "Document", init_document);
dom_class!(DocumentFragmentClass, "DocumentFragment", init_document_fragment);
dom_class!(TokenListClass, "DOMTokenList", init_token_list);
dom_class!(NodeListClass, "NodeList", init_node_list);
dom_class!(HtmlCollectionClass, "HTMLCollection", init_html_collection);

pub(crate) fn prototype_of<C: Class>(context: &mut Context) -> JsResult<JsObject> {
    context
        .get_global_class::<C>()
        .map(|c| c.prototype())
        .ok_or_else(|| JsNativeError::typ().with_message(format!("{} is not registered", C::NAME)).into())
}

/// Make `Sub` inherit from `Base`: its prototype and its constructor.
pub(crate) fn inherit<Sub: Class, Base: Class>(context: &mut Context) -> JsResult<()> {
    let sub = context.get_global_class::<Sub>();
    let base = context.get_global_class::<Base>();
    let (Some(sub), Some(base)) = (sub, base) else {
        return Err(JsNativeError::typ().with_message("class not registered").into());
    };
    sub.prototype().set_prototype(Some(base.prototype()));
    sub.constructor().set_prototype(Some(base.constructor()));
    Ok(())
}

/// Register the classes and the `document` global. `location` and the
/// host state must already be registered: `Document.prototype` reads them.
pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    crate::events::register(context)?;
    context.register_global_class::<NodeClass>()?;
    if let Some(node) = context.get_global_class::<NodeClass>() {
        crate::events::make_node_an_event_target(&node, context);
    }
    context.register_global_class::<ElementClass>()?;
    context.register_global_class::<HtmlElementClass>()?;
    context.register_global_class::<HtmlImageElementClass>()?;
    context.register_global_class::<CharacterDataClass>()?;
    context.register_global_class::<TextClass>()?;
    context.register_global_class::<CommentClass>()?;
    context.register_global_class::<DocumentClass>()?;
    context.register_global_class::<DocumentFragmentClass>()?;
    context.register_global_class::<TokenListClass>()?;
    context.register_global_class::<NodeListClass>()?;
    context.register_global_class::<HtmlCollectionClass>()?;
    inherit::<ElementClass, NodeClass>(context)?;
    inherit::<HtmlElementClass, ElementClass>(context)?;
    inherit::<HtmlImageElementClass, HtmlElementClass>(context)?;
    crate::forms::register::<HtmlElementClass>(context)?;
    // The rest of HTML's element interfaces, under `HTMLElement`; and the
    // `Object.prototype.toString` names of those with classes here.
    if let (Some(html), Some(element), Some(node)) =
        (context.get_global_class::<HtmlElementClass>(), context.get_global_class::<ElementClass>(), context.get_global_class::<NodeClass>())
    {
        crate::elements::register(
            (html.prototype(), html.constructor()),
            (element.prototype(), element.constructor()),
            (node.prototype(), node.constructor()),
            context,
        )?;
    }
    for (proto, name) in [
        (prototype_of::<HtmlElementClass>(context)?, "HTMLElement"),
        (prototype_of::<HtmlImageElementClass>(context)?, "HTMLImageElement"),
        (crate::forms::prototype(crate::forms::FormInterface::Form, context)?, "HTMLFormElement"),
        (crate::forms::prototype(crate::forms::FormInterface::Input, context)?, "HTMLInputElement"),
        (crate::forms::prototype(crate::forms::FormInterface::TextArea, context)?, "HTMLTextAreaElement"),
        (crate::forms::prototype(crate::forms::FormInterface::Select, context)?, "HTMLSelectElement"),
        (crate::forms::prototype(crate::forms::FormInterface::Option, context)?, "HTMLOptionElement"),
        (crate::forms::prototype(crate::forms::FormInterface::Button, context)?, "HTMLButtonElement"),
    ] {
        crate::elements::tag(&proto, name, context)?;
    }
    inherit::<CharacterDataClass, NodeClass>(context)?;
    inherit::<TextClass, CharacterDataClass>(context)?;
    inherit::<CommentClass, CharacterDataClass>(context)?;
    inherit::<DocumentClass, NodeClass>(context)?;
    inherit::<DocumentFragmentClass, NodeClass>(context)?;

    let proto = prototype_of::<DocumentClass>(context)?;
    let document = JsObject::from_proto_and_data(proto, DomNode { id: None });
    dom(context)?.borrow_mut().document = Some(document.clone());
    context.register_global_property(js_string!("document"), document, Attribute::ENUMERABLE)?;
    crate::view::register(context)?;
    crate::cssom::register(context)?;
    register_window_named_properties(context)?;
    Ok(())
}

fn add_getter(class: &mut ClassBuilder<'_>, name: &str, prop: Prop) {
    let get = getter(
        class.context(),
        name,
        NativeFunction::from_copy_closure_with_captures(get, prop),
    );
    class.accessor(JsString::from(name), Some(get), None, ATTR);
}

fn add_accessor(class: &mut ClassBuilder<'_>, name: &str, prop: Prop, set_prop: SetProp) {
    let get = getter(
        class.context(),
        name,
        NativeFunction::from_copy_closure_with_captures(get, prop),
    );
    let set = setter(
        class.context(),
        name,
        NativeFunction::from_copy_closure_with_captures(set, set_prop),
    );
    class.accessor(JsString::from(name), Some(get), Some(set), ATTR);
}

fn add_method(class: &mut ClassBuilder<'_>, name: &str, length: usize, method: Method) {
    class.method(
        JsString::from(name),
        length,
        NativeFunction::from_copy_closure_with_captures(call, method),
    );
}

fn add_mutator(class: &mut ClassBuilder<'_>, name: &str, length: usize, method: MutMethod) {
    class.method(
        JsString::from(name),
        length,
        NativeFunction::from_copy_closure_with_captures(mutate_call, method),
    );
}

fn add_query(class: &mut ClassBuilder<'_>, name: &str, method: QueryMethod) {
    class.method(
        JsString::from(name),
        1,
        NativeFunction::from_copy_closure_with_captures(query_call, method),
    );
}

/// The `ParentNode` mixin, on `Element`, `Document` and
/// `DocumentFragment`.
fn init_parent_node(class: &mut ClassBuilder<'_>) {
    for (name, prop) in [
        ("children", Prop::Children),
        ("firstElementChild", Prop::FirstElementChild),
        ("lastElementChild", Prop::LastElementChild),
        ("childElementCount", Prop::ChildElementCount),
    ] {
        add_getter(class, name, prop);
    }
    add_query(class, "querySelector", QueryMethod::QuerySelector);
    add_query(class, "querySelectorAll", QueryMethod::QuerySelectorAll);
    add_query(class, "getElementsByClassName", QueryMethod::GetElementsByClassName);
    add_query(class, "getElementsByTagName", QueryMethod::GetElementsByTagName);
    class.method(
        js_string!("getElementsByTagNameNS"),
        2,
        NativeFunction::from_fn_ptr(get_elements_by_tag_name_ns),
    );
    add_mutator(class, "append", 0, MutMethod::Append);
    add_mutator(class, "prepend", 0, MutMethod::Prepend);
    add_mutator(class, "replaceChildren", 0, MutMethod::ReplaceChildren);
}

/// The `ChildNode` mixin, on `Element` and `CharacterData`.
fn init_child_node(class: &mut ClassBuilder<'_>) {
    add_getter(class, "previousElementSibling", Prop::PreviousElementSibling);
    add_getter(class, "nextElementSibling", Prop::NextElementSibling);
    add_mutator(class, "remove", 0, MutMethod::Remove);
    add_mutator(class, "before", 0, MutMethod::Before);
    add_mutator(class, "after", 0, MutMethod::After);
    add_mutator(class, "replaceWith", 0, MutMethod::ReplaceWith);
}

/// `DocumentType`'s members on its prototype: `name`, `publicId`,
/// `systemId` and the `ChildNode` methods.
pub(crate) fn define_doctype(proto: &JsObject, context: &mut Context) -> JsResult<()> {
    use boa_engine::property::PropertyDescriptor;
    for (index, name) in ["name", "publicId", "systemId"].into_iter().enumerate() {
        let get = getter(context, name, NativeFunction::from_copy_closure_with_captures(doctype_get, index));
        proto.define_property_or_throw(JsString::from(name), PropertyDescriptor::builder().get(get).enumerable(true).configurable(true), context)?;
    }
    for (name, method) in [
        ("before", MutMethod::Before),
        ("after", MutMethod::After),
        ("replaceWith", MutMethod::ReplaceWith),
        ("remove", MutMethod::Remove),
    ] {
        let function = boa_engine::object::FunctionObjectBuilder::new(context.realm(), NativeFunction::from_copy_closure_with_captures(mutate_call, method))
            .name(JsString::from(name))
            .length(0)
            .build();
        proto.define_property_or_throw(
            JsString::from(name),
            PropertyDescriptor::builder().value(function).writable(true).enumerable(true).configurable(true),
            context,
        )?;
    }
    Ok(())
}

fn doctype_get(this: &JsValue, _: &[JsValue], index: &usize, context: &mut Context) -> JsResult<JsValue> {
    let id = node_id_of(this, context)?.ok_or_else(illegal_invocation)?;
    let shared = dom(context)?;
    let dom = shared.borrow();
    match &dom.doc.get(id).kind {
        NodeKind::Doctype { name, public_id, system_id } => Ok(js_str(match index {
            0 => name,
            1 => public_id,
            _ => system_id,
        })),
        _ => Err(illegal_invocation()),
    }
}

fn init_document_fragment(class: &mut ClassBuilder<'_>) -> JsResult<()> {
    init_parent_node(class);
    Ok(())
}

/// `NodeList` and `HTMLCollection` are proxies (`collection_proxy`)
/// whose prototype carries the generic methods: `item` reads `this[i]`,
/// iteration and `forEach` are the array ones, which work on anything
/// with a `length`.
fn init_collection(class: &mut ClassBuilder<'_>, html: bool) -> JsResult<()> {
    class.method(js_string!("item"), 1, NativeFunction::from_copy_closure_with_captures(collection_item, html));
    if html {
        class.method(js_string!("namedItem"), 1, NativeFunction::from_fn_ptr(collection_named_item));
    }
    let length = getter(class.context(), "length", NativeFunction::from_copy_closure_with_captures(collection_length, html));
    class.accessor(js_string!("length"), Some(length), None, ATTR);
    let context = class.context();
    let array = context.intrinsics().constructors().array().prototype();
    let values = array.get(js_string!("values"), context)?;
    let names: &[&str] = if html { &[] } else { &["forEach", "entries", "keys"] };
    let mut methods = Vec::new();
    for name in names {
        methods.push((*name, array.get(JsString::from(*name), context)?));
    }
    class.property(boa_engine::JsSymbol::iterator(), values.clone(), Attribute::WRITABLE | Attribute::CONFIGURABLE);
    // WebIDL §3.7.9: a value iterator's `entries`, `keys`, `values` and
    // `forEach` are the array's own functions, enumerable.
    if !html {
        class.property(js_string!("values"), values, Attribute::all());
    }
    for (name, f) in methods {
        class.property(JsString::from(name), f, Attribute::all());
    }
    Ok(())
}

/// The members of the collection `this` is, when it is of the interface
/// the member belongs to (`html`: an `HTMLCollection`, else a `NodeList`).
fn branded(this: &JsValue, html: bool, context: &mut Context) -> JsResult<(CollectionKind, Vec<NodeId>)> {
    let (kind, members) = collection_parts(this, context)?;
    if kind.is_node_list() == html {
        return Err(illegal_invocation());
    }
    Ok((kind, members))
}

/// `length`.
fn collection_length(this: &JsValue, _: &[JsValue], html: &bool, context: &mut Context) -> JsResult<JsValue> {
    let (_, members) = branded(this, *html, context)?;
    Ok((members.len() as f64).into())
}

fn arguments_required(member: &str, interface: &str) -> boa_engine::JsError {
    JsNativeError::typ()
        .with_message(format!("Failed to execute '{member}' on '{interface}': 1 argument required, but only 0 present."))
        .into()
}

fn init_node_list(class: &mut ClassBuilder<'_>) -> JsResult<()> {
    init_collection(class, false)
}

fn init_html_collection(class: &mut ClassBuilder<'_>) -> JsResult<()> {
    init_collection(class, true)
}

/// `list.item(index)` (an `unsigned long`): the member there, or null.
fn collection_item(this: &JsValue, args: &[JsValue], html: &bool, context: &mut Context) -> JsResult<JsValue> {
    let (_, members) = branded(this, *html, context)?;
    if args.is_empty() {
        return Err(arguments_required("item", if *html { "HTMLCollection" } else { "NodeList" }));
    }
    let index = args.get_or_undefined(0).to_u32(context)?;
    match members.get(index as usize) {
        Some(&id) => wrap(id, context),
        None => Ok(JsValue::null()),
    }
}

/// `collection.namedItem(name)`: the first element whose `id`, or (an
/// HTML element's) `name` attribute, is `name`.
fn collection_named_item(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (_, members) = branded(this, true, context)?;
    if args.is_empty() {
        return Err(arguments_required("namedItem", "HTMLCollection"));
    }
    let name = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    if name.is_empty() {
        return Ok(JsValue::null());
    }
    let found = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        members.iter().copied().find(|&m| dom.doc.element(m).is_some_and(|e| answers_to(e, &name)))
    };
    match found {
        Some(id) => wrap(id, context),
        None => Ok(JsValue::null()),
    }
}

fn init_node(class: &mut ClassBuilder<'_>) -> JsResult<()> {
    for (name, prop) in [
        ("nodeType", Prop::NodeType),
        ("nodeName", Prop::NodeName),
        ("parentNode", Prop::ParentNode),
        ("parentElement", Prop::ParentElement),
        ("childNodes", Prop::ChildNodes),
        ("firstChild", Prop::FirstChild),
        ("lastChild", Prop::LastChild),
        ("previousSibling", Prop::PreviousSibling),
        ("nextSibling", Prop::NextSibling),
        ("ownerDocument", Prop::OwnerDocument),
        ("isConnected", Prop::IsConnected),
        ("baseURI", Prop::BaseUri),
    ] {
        add_getter(class, name, prop);
    }
    add_accessor(class, "nodeValue", Prop::NodeValue, SetProp::NodeValue);
    add_accessor(class, "textContent", Prop::TextContent, SetProp::TextContent);
    add_method(class, "hasChildNodes", 0, Method::HasChildNodes);
    add_method(class, "contains", 1, Method::Contains);
    add_method(class, "isSameNode", 1, Method::IsSameNode);
    add_method(class, "isEqualNode", 1, Method::IsEqualNode);
    add_method(class, "compareDocumentPosition", 1, Method::CompareDocumentPosition);
    add_method(class, "lookupPrefix", 1, Method::LookupPrefix);
    add_method(class, "lookupNamespaceURI", 1, Method::LookupNamespaceUri);
    add_method(class, "isDefaultNamespace", 1, Method::IsDefaultNamespace);
    class.method(js_string!("getRootNode"), 0, NativeFunction::from_fn_ptr(get_root_node));
    add_mutator(class, "appendChild", 1, MutMethod::AppendChild);
    add_mutator(class, "insertBefore", 2, MutMethod::InsertBefore);
    add_mutator(class, "removeChild", 1, MutMethod::RemoveChild);
    add_mutator(class, "replaceChild", 2, MutMethod::ReplaceChild);
    add_mutator(class, "cloneNode", 0, MutMethod::CloneNode);
    add_mutator(class, "normalize", 0, MutMethod::Normalize);
    for (name, value) in [
        ("ELEMENT_NODE", 1),
        ("ATTRIBUTE_NODE", 2),
        ("TEXT_NODE", 3),
        ("CDATA_SECTION_NODE", 4),
        ("PROCESSING_INSTRUCTION_NODE", 7),
        ("COMMENT_NODE", 8),
        ("DOCUMENT_NODE", 9),
        ("DOCUMENT_TYPE_NODE", 10),
        ("DOCUMENT_FRAGMENT_NODE", 11),
        ("DOCUMENT_POSITION_DISCONNECTED", 0x01),
        ("DOCUMENT_POSITION_PRECEDING", 0x02),
        ("DOCUMENT_POSITION_FOLLOWING", 0x04),
        ("DOCUMENT_POSITION_CONTAINS", 0x08),
        ("DOCUMENT_POSITION_CONTAINED_BY", 0x10),
        ("DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC", 0x20),
    ] {
        class.property(JsString::from(name), value, Attribute::ENUMERABLE);
        class.static_property(JsString::from(name), value, Attribute::ENUMERABLE);
    }
    Ok(())
}

fn init_element(class: &mut ClassBuilder<'_>) -> JsResult<()> {
    for (name, prop) in [
        ("tagName", Prop::TagName),
        ("localName", Prop::LocalName),
        ("namespaceURI", Prop::NamespaceUri),
        ("prefix", Prop::Prefix),
        ("classList", Prop::ClassList),
        // `HTMLTemplateElement.content`; null on any other element.
        ("content", Prop::TemplateContent),
    ] {
        add_getter(class, name, prop);
    }
    init_child_node(class);
    add_mutator(class, "insertAdjacentElement", 2, MutMethod::InsertAdjacentElement);
    add_mutator(class, "insertAdjacentText", 2, MutMethod::InsertAdjacentText);
    add_mutator(class, "insertAdjacentHTML", 2, MutMethod::InsertAdjacentHtml);
    add_mutator(class, "setAttributeNS", 3, MutMethod::SetAttributeNs);
    add_mutator(class, "removeAttributeNS", 2, MutMethod::RemoveAttributeNs);
    add_method(class, "getAttributeNS", 2, Method::GetAttributeNs);
    add_method(class, "hasAttributeNS", 2, Method::HasAttributeNs);
    add_accessor(class, "id", Prop::Id, SetProp::Id);
    add_accessor(class, "className", Prop::ClassName, SetProp::ClassName);
    add_accessor(class, "innerHTML", Prop::InnerHtml, SetProp::InnerHtml);
    add_getter(class, "outerHTML", Prop::OuterHtml);
    add_getter(class, "dataset", Prop::Dataset);
    init_parent_node(class);
    add_query(class, "matches", QueryMethod::Matches);
    add_query(class, "closest", QueryMethod::Closest);
    add_method(class, "getAttribute", 1, Method::GetAttribute);
    add_method(class, "hasAttribute", 1, Method::HasAttribute);
    add_method(class, "hasAttributes", 0, Method::HasAttributes);
    add_method(class, "getAttributeNames", 0, Method::GetAttributeNames);
    add_mutator(class, "setAttribute", 2, MutMethod::SetAttribute);
    add_mutator(class, "removeAttribute", 1, MutMethod::RemoveAttribute);
    add_mutator(class, "toggleAttribute", 1, MutMethod::ToggleAttribute);
    crate::events::add_handler_attributes(class);
    crate::events::add_pointer_capture_methods(class);
    crate::view::add_element_geometry(class);
    crate::cssom::add_style_accessor(class);
    Ok(())
}

fn init_character_data(class: &mut ClassBuilder<'_>) -> JsResult<()> {
    add_accessor(class, "data", Prop::Data, SetProp::Data);
    add_getter(class, "length", Prop::Length);
    init_child_node(class);
    Ok(())
}

fn init_document(class: &mut ClassBuilder<'_>) -> JsResult<()> {
    for (name, prop) in [
        ("documentElement", Prop::DocumentElement),
        ("head", Prop::Head),
        ("body", Prop::Body),
    ] {
        add_getter(class, name, prop);
    }
    add_mutator(class, "createElement", 1, MutMethod::CreateElement);
    add_mutator(class, "createElementNS", 2, MutMethod::CreateElementNs);
    add_mutator(class, "createTextNode", 1, MutMethod::CreateTextNode);
    add_mutator(class, "createComment", 1, MutMethod::CreateComment);
    add_mutator(class, "createDocumentFragment", 0, MutMethod::CreateDocumentFragment);
    init_parent_node(class);
    crate::events::add_handler_attributes(class);
    add_query(class, "getElementById", QueryMethod::GetElementById);
    add_query(class, "getElementsByName", QueryMethod::GetElementsByName);
    let get = getter(
        class.context(),
        "scrollingElement",
        NativeFunction::from_fn_ptr(crate::view::document_scrolling_element),
    );
    class.accessor(js_string!("scrollingElement"), Some(get), None, ATTR);
    crate::view::add_document_geometry(class);
    // Item 3.1's properties, which read the tab's `DocumentInfo`.
    for (name, part) in [
        ("URL", DOC_URL),
        ("documentURI", DOC_URL),
        ("readyState", DOC_READY_STATE),
        ("characterSet", DOC_CHARSET),
        ("charset", DOC_CHARSET),
        ("inputEncoding", DOC_CHARSET),
        ("compatMode", DOC_COMPAT_MODE),
    ] {
        let get = getter(
            class.context(),
            name,
            NativeFunction::from_copy_closure_with_captures(document_get, part),
        );
        class.accessor(JsString::from(name), Some(get), None, ATTR);
    }
    let get_title = getter(
        class.context(),
        "title",
        NativeFunction::from_copy_closure_with_captures(document_get, DOC_TITLE),
    );
    let set_title = setter(class.context(), "title", NativeFunction::from_fn_ptr(document_set_title));
    class.accessor(js_string!("title"), Some(get_title), Some(set_title), ATTR);
    let get_domain = getter(
        class.context(),
        "domain",
        NativeFunction::from_copy_closure_with_captures(document_get, DOC_DOMAIN),
    );
    let set_domain = setter(class.context(), "domain", NativeFunction::from_fn_ptr(document_set_domain));
    class.accessor(js_string!("domain"), Some(get_domain), Some(set_domain), ATTR);
    let get_referrer = getter(
        class.context(),
        "referrer",
        NativeFunction::from_copy_closure_with_captures(document_get, crate::DOC_REFERRER),
    );
    class.accessor(js_string!("referrer"), Some(get_referrer), None, ATTR);
    let get_fonts = getter(class.context(), "fonts", NativeFunction::from_fn_ptr(crate::fonts::document_fonts));
    class.accessor(js_string!("fonts"), Some(get_fonts), None, ATTR);
    let get_forms = getter(class.context(), "forms", NativeFunction::from_fn_ptr(crate::forms::document_forms));
    class.accessor(js_string!("forms"), Some(get_forms), None, ATTR);
    let get_cookie = getter(class.context(), "cookie", NativeFunction::from_fn_ptr(crate::document_get_cookie));
    let set_cookie = setter(class.context(), "cookie", NativeFunction::from_fn_ptr(crate::document_set_cookie));
    class.accessor(js_string!("cookie"), Some(get_cookie), Some(set_cookie), ATTR);

    let context = class.context();
    let global = context.global_object();
    let location = global.get(js_string!("location"), context)?;
    class
        .property(js_string!("location"), location, Attribute::ENUMERABLE)
        .property(js_string!("defaultView"), global, Attribute::ENUMERABLE)
        .property(js_string!("contentType"), js_str("text/html"), Attribute::ENUMERABLE);
    Ok(())
}

fn init_token_list(class: &mut ClassBuilder<'_>) -> JsResult<()> {
    for (name, prop) in [("length", TokenProp::Length), ("value", TokenProp::Value)] {
        let get = getter(
            class.context(),
            name,
            NativeFunction::from_copy_closure_with_captures(token_get, prop),
        );
        let set = (name == "value").then(|| setter(class.context(), name, NativeFunction::from_fn_ptr(token_set_value)));
        class.accessor(JsString::from(name), Some(get), set, ATTR);
    }
    for (name, length, method) in [
        ("item", 1, TokenMethod::Item),
        ("contains", 1, TokenMethod::Contains),
        ("toString", 0, TokenMethod::ToString),
        ("add", 0, TokenMethod::Add),
        ("remove", 0, TokenMethod::Remove),
        ("toggle", 1, TokenMethod::Toggle),
        ("replace", 2, TokenMethod::Replace),
        ("supports", 1, TokenMethod::Supports),
        ("values", 0, TokenMethod::Values),
        ("keys", 0, TokenMethod::Keys),
        ("entries", 0, TokenMethod::Entries),
        ("forEach", 1, TokenMethod::ForEach),
    ] {
        class.method(
            JsString::from(name),
            length,
            NativeFunction::from_copy_closure_with_captures(token_call, method),
        );
    }
    let values = boa_engine::object::FunctionObjectBuilder::new(class.context().realm(), NativeFunction::from_copy_closure_with_captures(token_call, TokenMethod::Values))
        .name(js_string!("values"))
        .length(0)
        .build();
    class.property(boa_engine::JsSymbol::iterator(), values, Attribute::WRITABLE | Attribute::CONFIGURABLE);
    Ok(())
}

// ----- wrapping -----

/// Which prototype a node's wrapper gets.
#[derive(Clone, Copy)]
enum Proto {
    Node,
    Element,
    HtmlElement,
    HtmlImage,
    /// A form element's interface (`forms.rs`).
    Form(crate::forms::FormInterface),
    /// An interface made in `elements.rs`, by name.
    Made(&'static str),
    Text,
    Comment,
    DocumentFragment,
    /// A document other than the page's (`documents.rs`): an HTML one or
    /// an XML one.
    OtherDocument(bool),
    /// An interface on the global object, by name.
    Global(&'static str),
}

/// The wrapper for `id` in the lent document, made on first access.
pub(crate) fn wrap(id: NodeId, context: &mut Context) -> JsResult<JsValue> {
    let shared = dom(context)?;
    let proto = {
        let dom = shared.borrow();
        if id == dom.doc.root() {
            return Ok(dom.document.clone().map_or(JsValue::null(), JsValue::from));
        }
        if let Some(o) = dom.wrappers.get(&id) {
            return Ok(o.clone().into());
        }
        if !dom.doc.contains(id) {
            return Ok(JsValue::null());
        }
        match &dom.doc.get(id).kind {
            NodeKind::Element(e) if e.is_html() && &*e.name.local == "img" => Proto::HtmlImage,
            NodeKind::Element(e) if e.is_html() => match crate::forms::FormInterface::of(&e.name.local) {
                Some(i) => Proto::Form(i),
                None => match crate::elements::interface_for(&e.name.local) {
                    "HTMLElement" => Proto::HtmlElement,
                    name => Proto::Made(name),
                },
            },
            NodeKind::Element(e) if &*e.name.ns == "http://www.w3.org/2000/svg" => Proto::Made(crate::elements::svg_interface_for(&e.name.local)),
            NodeKind::Element(e) if &*e.name.ns == "http://www.w3.org/1998/Math/MathML" => Proto::Made("MathMLElement"),
            NodeKind::Element(_) => Proto::Element,
            NodeKind::Doctype { .. } => Proto::Made("DocumentType"),
            NodeKind::Text(_) if dom.doc.is_cdata(id) => Proto::Global("CDATASection"),
            NodeKind::ProcessingInstruction { .. } => Proto::Global("ProcessingInstruction"),
            NodeKind::Text(_) => Proto::Text,
            NodeKind::Comment(_) => Proto::Comment,
            NodeKind::DocumentFragment => Proto::DocumentFragment,
            NodeKind::Document => match dom.doc.other_document(id) {
                Some(d) => Proto::OtherDocument(d.html),
                None => Proto::Node,
            },
            _ => Proto::Node,
        }
    };
    if let Proto::OtherDocument(html) = proto {
        let content_type = shared.borrow().doc.other_document(id).map(|d| d.content_type.clone()).unwrap_or_default();
        let object = crate::documents::document_wrapper(id, html, &content_type, context)?;
        shared.borrow_mut().wrappers.insert(id, object.clone());
        return Ok(object.into());
    }
    let which = proto;
    let proto = match which {
        Proto::OtherDocument(..) => prototype_of::<DocumentClass>(context)?,
        Proto::Global(name) => match crate::members::interface_pair(name, context)? {
            Some((proto, _)) => proto,
            None => prototype_of::<NodeClass>(context)?,
        },
        Proto::Node => prototype_of::<NodeClass>(context)?,
        Proto::Element => prototype_of::<ElementClass>(context)?,
        Proto::HtmlElement => prototype_of::<HtmlElementClass>(context)?,
        Proto::HtmlImage => prototype_of::<HtmlImageElementClass>(context)?,
        Proto::Form(i) => crate::forms::prototype(i, context)?,
        Proto::Made(name) => match crate::elements::prototype(name, context) {
            Some(p) => p,
            None => prototype_of::<HtmlElementClass>(context)?,
        },
        Proto::Text => prototype_of::<TextClass>(context)?,
        Proto::Comment => prototype_of::<CommentClass>(context)?,
        Proto::DocumentFragment => prototype_of::<DocumentFragmentClass>(context)?,
    };
    let exotic = matches!(which, Proto::Form(crate::forms::FormInterface::Form | crate::forms::FormInterface::Select));
    let mut obj = JsObject::from_proto_and_data(proto, DomNode { id: Some(id) });
    if exotic {
        obj = exotic_wrapper(obj, id, context)?;
    }
    shared.borrow_mut().wrappers.insert(id, obj.clone());
    Ok(obj.into())
}

fn wrap_opt(id: Option<NodeId>, context: &mut Context) -> JsResult<JsValue> {
    match id {
        Some(id) => wrap(id, context),
        None => Ok(JsValue::null()),
    }
}

/// What a read produced, before wrapping (which needs the borrow released).
enum Out {
    Value(JsValue),
    Node(Option<NodeId>),
    /// A static `NodeList` (`querySelectorAll`).
    Nodes(Vec<NodeId>),
    /// A live collection: a `NodeList` for `childNodes`, an
    /// `HTMLCollection` for the rest.
    Live(CollectionKind),
    TokenList(NodeId),
    Dataset(NodeId),
}

fn finish(out: Out, context: &mut Context) -> JsResult<JsValue> {
    match out {
        Out::Value(v) => Ok(v),
        Out::Node(id) => wrap_opt(id, context),
        Out::Nodes(ids) => collection_proxy(CollectionKind::Static(ids), context),
        Out::Live(kind) => collection_proxy(kind, context),
        Out::TokenList(id) => {
            let shared = dom(context)?;
            if let Some(o) = shared.borrow().token_lists.get(&id) {
                return Ok(o.clone().into());
            }
            let proto = prototype_of::<TokenListClass>(context)?;
            let list = JsObject::from_proto_and_data(proto, TokenList { id, attr: "class", supported: None });
            shared.borrow_mut().token_lists.insert(id, list.clone());
            Ok(list.into())
        }
        Out::Dataset(id) => {
            let shared = dom(context)?;
            if let Some(o) = shared.borrow().datasets.get(&id) {
                return Ok(o.clone().into());
            }
            let proxy = dataset_proxy(id, context)?;
            if let Some(o) = proxy.as_object() {
                shared.borrow_mut().datasets.insert(id, o.clone());
            }
            Ok(proxy)
        }
    }
}

/// Which node kinds a property or method is defined on; anything else
/// is an "Illegal invocation" `TypeError`, as in browsers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Receiver {
    Any,
    Element,
    CharacterData,
    /// `Element`, `Document` or `DocumentFragment`.
    ParentNode,
    /// `Element` or `CharacterData`.
    ChildNode,
    Document,
}

fn check_receiver(doc: &Document, id: NodeId, receiver: Receiver) -> Result<(), Fail> {
    let kind = &doc.get(id).kind;
    let ok = match receiver {
        Receiver::Any => true,
        Receiver::Element => matches!(kind, NodeKind::Element(_)),
        Receiver::CharacterData => {
            matches!(kind, NodeKind::Text(_) | NodeKind::Comment(_) | NodeKind::ProcessingInstruction { .. })
        }
        Receiver::ParentNode => {
            matches!(kind, NodeKind::Element(_) | NodeKind::Document | NodeKind::DocumentFragment)
        }
        Receiver::ChildNode => matches!(
            kind,
            NodeKind::Element(_) | NodeKind::Text(_) | NodeKind::Comment(_) | NodeKind::ProcessingInstruction { .. }
        ),
        Receiver::Document => matches!(kind, NodeKind::Document),
    };
    if ok { Ok(()) } else { Err(Fail::Type("Illegal invocation".to_owned())) }
}

// ----- properties -----

#[derive(Clone, Trace, Finalize)]
enum Prop {
    NodeType,
    NodeName,
    NodeValue,
    ParentNode,
    ParentElement,
    ChildNodes,
    FirstChild,
    LastChild,
    PreviousSibling,
    NextSibling,
    OwnerDocument,
    IsConnected,
    BaseUri,
    TextContent,
    TagName,
    LocalName,
    NamespaceUri,
    Prefix,
    Id,
    ClassName,
    ClassList,
    Children,
    FirstElementChild,
    LastElementChild,
    PreviousElementSibling,
    NextElementSibling,
    ChildElementCount,
    Data,
    Length,
    DocumentElement,
    Head,
    Body,
    InnerHtml,
    OuterHtml,
    Dataset,
    TemplateContent,
}

fn get(this: &JsValue, _: &[JsValue], prop: &Prop, context: &mut Context) -> JsResult<JsValue> {
    let node = this_node(this, context)?;
    let out = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        if let Some(id) = node.resolve(&dom.doc)
            && let Err(fail) = check_receiver(&dom.doc, id, prop_receiver(prop))
        {
            drop(dom);
            return Err(fail.into_error(context));
        }
        read(&dom.doc, &node, prop.clone())
    };
    finish(out, context)
}

fn prop_receiver(prop: &Prop) -> Receiver {
    use Prop::*;
    match prop {
        TagName | LocalName | NamespaceUri | Prefix | Id | ClassName | ClassList | InnerHtml | OuterHtml | Dataset
        | TemplateContent => Receiver::Element,
        Children | FirstElementChild | LastElementChild | ChildElementCount => Receiver::ParentNode,
        PreviousElementSibling | NextElementSibling => Receiver::ChildNode,
        Data | Length => Receiver::CharacterData,
        DocumentElement | Head | Body => Receiver::Document,
        _ => Receiver::Any,
    }
}

/// `nodeName` and `tagName`: upper-case for HTML elements, the qualified
/// name otherwise.
fn element_name(e: &browser_dom::Element) -> String {
    let local = &*e.name.local;
    if e.is_html() {
        local.to_ascii_uppercase()
    } else {
        match &e.name.prefix {
            Some(prefix) => format!("{prefix}:{local}"),
            None => local.to_owned(),
        }
    }
}

/// `element_name` for the element `id`: upper-case only for an HTML
/// element of an HTML document (DOM §4.9, "HTML-uppercased qualified
/// name").
fn element_name_in(doc: &Document, id: NodeId, e: &browser_dom::Element) -> String {
    if e.is_html() && !doc.in_html_document(id) {
        return match &e.name.prefix {
            Some(prefix) => format!("{prefix}:{}", &*e.name.local),
            None => e.name.local.to_string(),
        };
    }
    element_name(e)
}

/// `Node.baseURI`: the node document's document base URL, serialized.
fn base_uri(doc: &Document) -> String {
    doc.base_url.as_ref().map_or_else(|| "about:blank".to_owned(), |u| u.to_string())
}

fn read(doc: &Document, node: &DomNode, prop: Prop) -> Out {
    use Prop::*;
    let Some(id) = node.resolve(doc) else {
        // The node was freed: it reads as detached and empty.
        return match (prop, node.id) {
            (ChildNodes, _) => Out::Live(CollectionKind::ChildNodes(node.clone())),
            (Children, _) => Out::Live(CollectionKind::Children(node.clone())),
            (IsConnected, _) => Out::Value(false.into()),
            (BaseUri, _) => Out::Value(js_str(&base_uri(doc))),
            (ChildElementCount | Length | NodeType, _) => Out::Value(0.into()),
            (NodeName | TagName | LocalName | Id | ClassName | Data | TextContent | InnerHtml | OuterHtml, _) => {
                Out::Value(js_str(""))
            }
            (ClassList, Some(id)) => Out::TokenList(id),
            (Dataset, Some(id)) => Out::Dataset(id),
            _ => Out::Value(JsValue::null()),
        };
    };
    let node = doc.get(id);
    let element = node.as_element();
    let is_element = |n: NodeId| doc.get(n).is_element();
    match prop {
        NodeType => Out::Value(
            match &node.kind {
                NodeKind::Element(_) => 1,
                NodeKind::Text(_) if doc.is_cdata(id) => 4,
                NodeKind::Text(_) => 3,
                NodeKind::ProcessingInstruction { .. } => 7,
                NodeKind::Comment(_) => 8,
                NodeKind::Document => 9,
                NodeKind::Doctype { .. } => 10,
                NodeKind::DocumentFragment => 11,
                // Never handed to script (the tab answers with the
                // element); an element-like answer if one ever were.
                NodeKind::PseudoElement(_) => 1,
            }
            .into(),
        ),
        NodeName => Out::Value(js_str(&match &node.kind {
            NodeKind::Element(e) => element_name_in(doc, id, e),
            NodeKind::Text(_) if doc.is_cdata(id) => "#cdata-section".to_owned(),
            NodeKind::Text(_) => "#text".to_owned(),
            NodeKind::ProcessingInstruction { target, .. } => target.clone(),
            NodeKind::Comment(_) => "#comment".to_owned(),
            NodeKind::Document => "#document".to_owned(),
            NodeKind::DocumentFragment => "#document-fragment".to_owned(),
            NodeKind::Doctype { name, .. } => name.clone(),
            NodeKind::PseudoElement(browser_dom::PseudoKind::Before) => "::before".to_owned(),
            NodeKind::PseudoElement(browser_dom::PseudoKind::After) => "::after".to_owned(),
        })),
        NodeValue | Data => match &node.kind {
            NodeKind::Text(t) | NodeKind::Comment(t) | NodeKind::ProcessingInstruction { data: t, .. } => {
                Out::Value(js_str(t))
            }
            _ => Out::Value(if matches!(prop, Data) { js_str("") } else { JsValue::null() }),
        },
        Length => Out::Value(match &node.kind {
            NodeKind::Text(t) | NodeKind::Comment(t) | NodeKind::ProcessingInstruction { data: t, .. } => {
                (t.encode_utf16().count() as i32).into()
            }
            _ => 0.into(),
        }),
        TextContent => match &node.kind {
            NodeKind::Document | NodeKind::Doctype { .. } => Out::Value(JsValue::null()),
            NodeKind::Element(_) | NodeKind::DocumentFragment | NodeKind::PseudoElement(_) => {
                Out::Value(js_str(&doc.text_content(id)))
            }
            NodeKind::Text(t) | NodeKind::Comment(t) | NodeKind::ProcessingInstruction { data: t, .. } => {
                Out::Value(js_str(t))
            }
        },
        ParentNode => Out::Node(node.parent),
        ParentElement => Out::Node(node.parent.filter(|&p| is_element(p))),
        ChildNodes => Out::Live(CollectionKind::ChildNodes(DomNode { id: Some(id) })),
        FirstChild => Out::Node(node.first_child),
        LastChild => Out::Node(node.last_child),
        PreviousSibling => Out::Node(node.prev_sibling),
        NextSibling => Out::Node(node.next_sibling),
        OwnerDocument => {
            let owner = doc.node_document(id);
            Out::Node((id != owner).then_some(owner))
        }
        // Connected to any document, the page's or another (DOM §4.2.2).
        IsConnected => Out::Value(
            (doc.is_connected(id)
                || (doc.has_other_documents() && matches!(doc.get(doc.ancestors(id).last().unwrap_or(id)).kind, NodeKind::Document)))
            .into(),
        ),
        BaseUri => Out::Value(js_str(&match doc.other_document(doc.node_document(id)) {
            Some(_) => doc.node_base_url(id).map_or_else(|| "about:blank".to_owned(), |u| u.to_string()),
            None => base_uri(doc),
        })),
        TagName => Out::Value(element.map_or(JsValue::null(), |e| js_str(&element_name_in(doc, id, e)))),
        LocalName => Out::Value(element.map_or(JsValue::null(), |e| js_str(&e.name.local))),
        NamespaceUri => Out::Value(element.map_or(JsValue::null(), |e| js_str(&e.name.ns))),
        Prefix => Out::Value(
            element
                .and_then(|e| e.name.prefix.as_ref())
                .map_or(JsValue::null(), |p| js_str(p)),
        ),
        Id => Out::Value(js_str(element.and_then(|e| e.id()).unwrap_or(""))),
        ClassName => Out::Value(js_str(element.and_then(|e| e.attr("class")).unwrap_or(""))),
        ClassList => {
            if element.is_some() {
                Out::TokenList(id)
            } else {
                Out::Value(JsValue::null())
            }
        }
        Children => Out::Live(CollectionKind::Children(DomNode { id: Some(id) })),
        FirstElementChild => Out::Node(doc.children(id).find(|&c| is_element(c))),
        LastElementChild => Out::Node(doc.children(id).filter(|&c| is_element(c)).last()),
        PreviousElementSibling => {
            let mut cur = node.prev_sibling;
            while let Some(s) = cur {
                if is_element(s) {
                    break;
                }
                cur = doc.prev_sibling(s);
            }
            Out::Node(cur)
        }
        NextElementSibling => {
            let mut cur = node.next_sibling;
            while let Some(s) = cur {
                if is_element(s) {
                    break;
                }
                cur = doc.next_sibling(s);
            }
            Out::Node(cur)
        }
        ChildElementCount => Out::Value((doc.children(id).filter(|&c| is_element(c)).count() as i32).into()),
        DocumentElement => Out::Node(doc.document_element_of(id)),
        Head => Out::Node(doc.head_of(id)),
        Body => Out::Node(doc.body_of(id)),
        InnerHtml => Out::Value(js_str(&doc.serialize_html(id, false))),
        OuterHtml => Out::Value(js_str(&doc.serialize_html(id, true))),
        TemplateContent => Out::Node(element.and_then(|e| e.template_contents)),
        Dataset => {
            if element.is_some() {
                Out::Dataset(id)
            } else {
                Out::Value(JsValue::null())
            }
        }
    }
}

// ----- methods -----

#[derive(Clone, Trace, Finalize)]
enum Method {
    HasChildNodes,
    Contains,
    IsSameNode,
    IsEqualNode,
    CompareDocumentPosition,
    LookupPrefix,
    LookupNamespaceUri,
    IsDefaultNamespace,
    GetAttribute,
    HasAttribute,
    HasAttributes,
    GetAttributeNames,
    GetAttributeNs,
    HasAttributeNs,
}

// ----- comparing nodes and namespaces (DOM §4.4) -----

/// DOM's "equals": the same type and the type's data (a doctype's name
/// and ids; an element's namespace, prefix, local name and attributes,
/// in any order; a text's or comment's data; an instruction's target and
/// data), then the same number of children, each equal in order.
fn nodes_equal(doc: &browser_dom::Document, a: NodeId, b: NodeId) -> bool {
    use browser_dom::NodeKind as K;
    let same = match (&doc.get(a).kind, &doc.get(b).kind) {
        (K::Document, K::Document) | (K::DocumentFragment, K::DocumentFragment) => true,
        (K::Doctype { name: n1, public_id: p1, system_id: s1 }, K::Doctype { name: n2, public_id: p2, system_id: s2 }) => {
            n1 == n2 && p1 == p2 && s1 == s2
        }
        (K::Element(e1), K::Element(e2)) => {
            e1.name.ns == e2.name.ns
                && e1.name.prefix == e2.name.prefix
                && e1.name.local == e2.name.local
                && e1.attrs.len() == e2.attrs.len()
                && e1.attrs.iter().all(|x| {
                    e2.attrs.iter().any(|y| x.name.ns == y.name.ns && x.name.local == y.name.local && x.value == y.value)
                })
        }
        (K::Text(t1), K::Text(t2)) | (K::Comment(t1), K::Comment(t2)) => t1 == t2,
        (K::ProcessingInstruction { target: t1, data: d1 }, K::ProcessingInstruction { target: t2, data: d2 }) => t1 == t2 && d1 == d2,
        _ => false,
    };
    if !same {
        return false;
    }
    let (mut x, mut y) = (doc.children(a), doc.children(b));
    loop {
        match (x.next(), y.next()) {
            (None, None) => return true,
            (Some(c1), Some(c2)) if nodes_equal(doc, c1, c2) => {}
            _ => return false,
        }
    }
}

/// A node's root: its topmost ancestor, or itself.
fn root_of(doc: &browser_dom::Document, id: NodeId) -> NodeId {
    doc.ancestors(id).last().unwrap_or(id)
}

/// Whether `a` comes before `b` in tree order (one tree, neither the
/// other's ancestor).
fn precedes(doc: &browser_dom::Document, a: NodeId, b: NodeId) -> bool {
    // Each one's chain from the root; past the shared part, the order of
    // the two diverging siblings decides.
    let chain = |id: NodeId| {
        let mut c: Vec<NodeId> = doc.ancestors(id).collect();
        c.reverse();
        c.push(id);
        c
    };
    let (ca, cb) = (chain(a), chain(b));
    let shared = ca.iter().zip(&cb).take_while(|(x, y)| x == y).count();
    let (Some(&sa), Some(&sb)) = (ca.get(shared), cb.get(shared)) else { return ca.len() < cb.len() };
    let mut sibling = doc.next_sibling(sa);
    while let Some(s) = sibling {
        if s == sb {
            return true;
        }
        sibling = doc.next_sibling(s);
    }
    false
}

/// DOM's `compareDocumentPosition`, with `this` as node 2 and `other` as
/// node 1: 0 for the same node; disconnected (with an order of our own,
/// kept consistent) for nodes of different trees; contains plus preceding
/// for an ancestor; contained-by plus following for a descendant; else
/// preceding or following.
fn compare_position(doc: &browser_dom::Document, this: NodeId, other: NodeId) -> u32 {
    const DISCONNECTED: u32 = 0x01;
    const PRECEDING: u32 = 0x02;
    const FOLLOWING: u32 = 0x04;
    const CONTAINS: u32 = 0x08;
    const CONTAINED_BY: u32 = 0x10;
    const IMPLEMENTATION_SPECIFIC: u32 = 0x20;
    if this == other {
        return 0;
    }
    if root_of(doc, this) != root_of(doc, other) {
        let order = if other < this { PRECEDING } else { FOLLOWING };
        return DISCONNECTED | IMPLEMENTATION_SPECIFIC | order;
    }
    if doc.ancestors(this).any(|a| a == other) {
        return CONTAINS | PRECEDING;
    }
    if doc.ancestors(other).any(|a| a == this) {
        return CONTAINED_BY | FOLLOWING;
    }
    if precedes(doc, other, this) { PRECEDING } else { FOLLOWING }
}

/// The element whose namespace lookups a node defers to: an element
/// itself, a document's document element, another node's parent element;
/// none for a doctype or a fragment.
fn lookup_element(doc: &browser_dom::Document, id: NodeId) -> Option<NodeId> {
    use browser_dom::NodeKind as K;
    match &doc.get(id).kind {
        K::Element(_) => Some(id),
        K::Document => doc.document_element(),
        K::Doctype { .. } | K::DocumentFragment => None,
        _ => doc.parent(id).filter(|&p| doc.get(p).is_element()),
    }
}

/// DOM's "locate a namespace prefix": the element's own prefix when its
/// namespace is `namespace`, else the local name of an `xmlns:` attribute
/// declaring it, else the parent element's answer.
fn lookup_prefix(doc: &browser_dom::Document, id: NodeId, namespace: &str) -> Option<String> {
    let mut cur = lookup_element(doc, id);
    while let Some(e_id) = cur {
        let e = doc.element(e_id)?;
        if &*e.name.ns == namespace
            && let Some(p) = &e.name.prefix
        {
            return Some(p.to_string());
        }
        if let Some(a) = e.attrs.iter().find(|a| a.name.prefix.as_deref() == Some("xmlns") && &*a.value == namespace) {
            return Some(a.name.local.to_string());
        }
        cur = doc.parent(e_id).filter(|&p| doc.get(p).is_element());
    }
    None
}

/// DOM's "locate a namespace" for `prefix` (none for the default one):
/// `xml` and `xmlns` are fixed; an element whose prefix it is gives its
/// namespace; an `xmlns:prefix` (or, for the default, an `xmlns`)
/// attribute in the XMLNS namespace gives its value (none when empty);
/// else the parent element's answer.
fn locate_namespace(doc: &browser_dom::Document, id: NodeId, prefix: Option<&str>) -> Option<String> {
    const XML: &str = "http://www.w3.org/XML/1998/namespace";
    const XMLNS: &str = "http://www.w3.org/2000/xmlns/";
    let mut cur = lookup_element(doc, id);
    while let Some(e_id) = cur {
        let e = doc.element(e_id)?;
        match prefix {
            Some("xml") => return Some(XML.to_owned()),
            Some("xmlns") => return Some(XMLNS.to_owned()),
            _ => {}
        }
        if !e.name.ns.is_empty() && e.name.prefix.as_deref() == prefix {
            return Some(e.name.ns.to_string());
        }
        let declared = e.attrs.iter().find(|a| {
            &*a.name.ns == XMLNS
                && match prefix {
                    Some(p) => a.name.prefix.as_deref() == Some("xmlns") && &*a.name.local == p,
                    None => a.name.prefix.is_none() && &*a.name.local == "xmlns",
                }
        });
        if let Some(a) = declared {
            return (!a.value.is_empty()).then(|| a.value.to_string());
        }
        cur = doc.parent(e_id).filter(|&p| doc.get(p).is_element());
    }
    None
}

/// `getRootNode(options)`: the node's root (`composed` changes nothing:
/// there are no shadow trees). The option is still read, as the
/// dictionary's conversion does.
fn get_root_node(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let node = this_node(this, context)?;
    if let Some(options) = args.get_or_undefined(0).as_object() {
        let _ = options.get(js_string!("composed"), context)?.to_boolean();
    }
    let root = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        let Some(id) = node.resolve(&dom.doc) else { return Ok(this.clone()) };
        root_of(&dom.doc, id)
    };
    wrap(root, context)
}

/// A namespace argument: null and undefined mean no namespace.
fn namespace_arg(args: &[JsValue], index: usize, context: &mut Context) -> JsResult<String> {
    let v = args.get_or_undefined(index);
    if v.is_null_or_undefined() {
        return Ok(String::new());
    }
    Ok(v.to_string(context)?.to_std_string_escaped())
}

fn call(this: &JsValue, args: &[JsValue], method: &Method, context: &mut Context) -> JsResult<JsValue> {
    let node = this_node(this, context)?;
    // Attribute names are read before the borrow: `to_string` runs script.
    let name = match method {
        Method::GetAttribute | Method::HasAttribute => {
            Some(args.get_or_undefined(0).to_string(context)?.to_std_string_escaped())
        }
        Method::GetAttributeNs | Method::HasAttributeNs => {
            Some(args.get_or_undefined(1).to_string(context)?.to_std_string_escaped())
        }
        _ => None,
    };
    let ns = match method {
        Method::GetAttributeNs | Method::HasAttributeNs => Some(namespace_arg(args, 0, context)?),
        // A namespace or prefix: null, undefined (and, as the standard
        // says, the empty string) mean none.
        Method::LookupPrefix | Method::LookupNamespaceUri | Method::IsDefaultNamespace => Some(namespace_arg(args, 0, context)?),
        _ => None,
    };
    // The other node: `isEqualNode` takes null; both throw for a value
    // that is not a node.
    let other = match method {
        Method::IsEqualNode | Method::CompareDocumentPosition => {
            let value = args.get_or_undefined(0);
            let equal = matches!(method, Method::IsEqualNode);
            let what = if equal { "isEqualNode" } else { "compareDocumentPosition" };
            match arg_node(args, 0, context) {
                Some(n) => Some(n),
                None if value.is_null_or_undefined() && equal => None,
                None => {
                    return Err(JsNativeError::typ()
                        .with_message(format!("Failed to execute '{what}' on 'Node': parameter 1 is not of type 'Node'."))
                        .into());
                }
            }
        }
        _ => None,
    };
    let shared = dom(context)?;
    let dom = shared.borrow();
    let doc = &dom.doc;
    let Some(id) = node.resolve(doc) else {
        return Ok(match method {
            Method::GetAttribute | Method::GetAttributeNs => JsValue::null(),
            Method::GetAttributeNames => JsArray::from_iter(Vec::<JsValue>::new(), context).into(),
            _ => false.into(),
        });
    };
    let receiver = match method {
        Method::HasChildNodes
        | Method::Contains
        | Method::IsSameNode
        | Method::IsEqualNode
        | Method::CompareDocumentPosition
        | Method::LookupPrefix
        | Method::LookupNamespaceUri
        | Method::IsDefaultNamespace => Receiver::Any,
        _ => Receiver::Element,
    };
    if let Err(fail) = check_receiver(doc, id, receiver) {
        drop(dom);
        return Err(fail.into_error(context));
    }
    let element = doc.get(id).as_element();
    // HTML elements match attribute names case-insensitively.
    let attr_name = |e: &browser_dom::Element| {
        let name = name.clone().unwrap_or_default();
        if e.is_html() { name.to_ascii_lowercase() } else { name }
    };
    Ok(match method {
        Method::HasChildNodes => doc.first_child(id).is_some().into(),
        Method::Contains => {
            let other = arg_node_in(args, 0, &dom).and_then(|n| n.resolve(doc));
            other.is_some_and(|o| o == id || doc.ancestors(o).any(|a| a == id)).into()
        }
        Method::IsSameNode => arg_node_in(args, 0, &dom).and_then(|n| n.resolve(doc)).is_some_and(|o| o == id).into(),
        Method::IsEqualNode => other.and_then(|n| n.resolve(doc)).is_some_and(|o| nodes_equal(doc, id, o)).into(),
        Method::CompareDocumentPosition => match other.and_then(|n| n.resolve(doc)) {
            Some(o) => compare_position(doc, id, o).into(),
            None => (0x01 | 0x20 | 0x04).into(),
        },
        Method::LookupPrefix => match ns.as_deref().filter(|n| !n.is_empty()) {
            Some(n) => lookup_prefix(doc, id, n).map_or(JsValue::null(), |p| js_str(&p)),
            None => JsValue::null(),
        },
        Method::LookupNamespaceUri => {
            let prefix = ns.as_deref().filter(|p| !p.is_empty());
            locate_namespace(doc, id, prefix).map_or(JsValue::null(), |n| js_str(&n))
        }
        Method::IsDefaultNamespace => {
            let want = ns.as_deref().filter(|n| !n.is_empty());
            (locate_namespace(doc, id, None).as_deref() == want).into()
        }
        Method::GetAttribute => element
            .and_then(|e| e.attr_qualified(&attr_name(e)))
            .map_or(JsValue::null(), js_str),
        Method::HasAttribute => element.is_some_and(|e| e.attr_qualified(&attr_name(e)).is_some()).into(),
        Method::HasAttributes => element.is_some_and(|e| !e.attrs.is_empty()).into(),
        Method::GetAttributeNs => element
            .and_then(|e| e.attr_ns(ns.as_deref().unwrap_or(""), name.as_deref().unwrap_or("")))
            .map_or(JsValue::null(), js_str),
        Method::HasAttributeNs => element
            .is_some_and(|e| e.attr_ns(ns.as_deref().unwrap_or(""), name.as_deref().unwrap_or("")).is_some())
            .into(),
        Method::GetAttributeNames => {
            let names: Vec<JsValue> = element
                .map(|e| e.attrs.iter().map(|a| js_str(&a.name.local)).collect())
                .unwrap_or_default();
            JsArray::from_iter(names, context).into()
        }
    })
}

// ----- mutation -----

/// Why a mutation was refused: a `DOMException` by name, or a `TypeError`.
enum Fail {
    Dom(&'static str, String),
    Type(String),
}

impl Fail {
    fn hierarchy(msg: &str) -> Self {
        Fail::Dom("HierarchyRequestError", msg.to_owned())
    }

    fn into_error(self, context: &mut Context) -> boa_engine::JsError {
        match self {
            Fail::Dom(name, msg) => dom_exception(name, &msg, context),
            Fail::Type(msg) => JsNativeError::typ().with_message(msg).into(),
        }
    }
}

/// Replace the text of a text, comment or processing instruction node.
fn set_data(doc: &mut Document, id: NodeId, text: String) {
    // The live ranges' boundary points in the node move (DOM's "replace
    // data").
    let old = match &doc.get(id).kind {
        NodeKind::Text(t) | NodeKind::Comment(t) | NodeKind::ProcessingInstruction { data: t, .. } => t.encode_utf16().count() as u32,
        _ => 0,
    };
    doc.ranges_data_replaced(id, old, text.encode_utf16().count() as u32);
    match &mut doc.get_mut(id).kind {
        NodeKind::Text(t) | NodeKind::Comment(t) | NodeKind::ProcessingInstruction { data: t, .. } => *t = text,
        _ => {}
    }
    // A `<style>`'s text changed: its sheet is parsed with the base of now.
    doc.note_text_changed(id);
}

/// Replace every child of `id` with one text node (none for empty text).
fn replace_children_with_text(dom: &mut Dom, id: NodeId, text: &str) {
    let children: Vec<NodeId> = dom.doc.children(id).collect();
    // The DOM's "replace all": one record for the whole exchange.
    dom.doc.suppress_mutations();
    for &c in &children {
        dom.discard(c);
    }
    let mut added = Vec::new();
    if !text.is_empty() {
        let t = dom.doc.create_text(text);
        dom.doc.append_child(id, t);
        added.push(t);
    }
    dom.doc.resume_mutations();
    log_replace_all(&mut dom.doc, id, added, children);
}

/// The DOM's "string replace all" made by the engine itself (an
/// `<output>`'s reset): what the `textContent` setter does to the element
/// `id`, with the change noted for the restyle when it is connected.
pub(crate) fn string_replace_all(dom: &mut Dom, id: NodeId, text: &str) {
    dom.generation += 1;
    let connected = dom.doc.is_connected(id);
    let held = holds_sheet(&dom.doc, &dom.doc.children(id).collect::<Vec<_>>());
    replace_children_with_text(dom, id, text);
    if connected {
        if held {
            dom.note_sheet_children(id);
        } else {
            let inserted = dom.doc.children(id).collect();
            dom.note_children(id, inserted, vec![SiblingGap::default()]);
        }
    }
}

/// The record of a "replace all": every old child removed, the new ones
/// added; none when both lists are empty.
fn log_replace_all(doc: &mut Document, parent: NodeId, added: Vec<NodeId>, removed: Vec<NodeId>) {
    if !doc.mutations_observed() || (added.is_empty() && removed.is_empty()) {
        return;
    }
    doc.log_mutation(TreeMutation::ChildList {
        parent,
        added,
        removed,
        previous: None,
        next: None,
    });
}

/// An attribute name a script may set: not empty, no whitespace or
/// markup characters.
pub(crate) fn valid_attribute_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|c| c.is_ascii_whitespace() || c.is_ascii_control() || matches!(c, '"' | '\'' | '>' | '/' | '='))
}

/// An element name `createElement` accepts: DOM's "valid element local
/// name" (a letter and then anything but white space, U+0000, `/` and
/// `>`; or `:`, `_` or a non-ASCII character and then name characters).
fn valid_element_name(name: &str) -> bool {
    browser_dom::custom::is_valid_element_local_name(name)
}

#[derive(Clone, Trace, Finalize)]
enum SetProp {
    NodeValue,
    TextContent,
    Data,
    Id,
    ClassName,
    InnerHtml,
}

/// Replace every child of element `id` with the nodes `html` parses to
/// in its context (`innerHTML = `). A `<template>` gets them in its
/// contents.
fn replace_children_with_html(dom: &mut Dom, id: NodeId, html: &str) {
    let target = dom
        .doc
        .get(id)
        .as_element()
        .and_then(|e| e.template_contents)
        .unwrap_or(id);
    let children: Vec<NodeId> = dom.doc.children(target).collect();
    // One "replace all": the parser's own insertions (of detached nodes)
    // and the exchange make a single record.
    dom.doc.suppress_mutations();
    for &c in &children {
        dom.discard(c);
    }
    let nodes = dom.doc.parse_fragment(id, html);
    for &n in &nodes {
        dom.doc.append_child(target, n);
    }
    dom.doc.resume_mutations();
    log_replace_all(&mut dom.doc, target, nodes, children);
}

fn set(this: &JsValue, args: &[JsValue], prop: &SetProp, context: &mut Context) -> JsResult<JsValue> {
    // Each of these setters is `[CEReactions]`.
    crate::custom::with_reactions(context, |context| {
        let result = set_prop(this, args, prop, context);
        // `innerHTML` may have made `<img>` elements; `textContent` may have
        // taken some out of a `<picture>`.
        flush_images(context);
        crate::observers::drain(context);
        result
    })
}

fn set_prop(this: &JsValue, args: &[JsValue], prop: &SetProp, context: &mut Context) -> JsResult<JsValue> {
    let node = this_node(this, context)?;
    let value = args.get_or_undefined(0);
    // `nodeValue` and `textContent` take null as the empty string.
    let text = if value.is_null_or_undefined() && matches!(prop, SetProp::NodeValue | SetProp::TextContent) {
        String::new()
    } else {
        value.to_string(context)?.to_std_string_escaped()
    };
    let shared = dom(context)?;
    let mut dom = shared.borrow_mut();
    let Some(id) = node.resolve(&dom.doc) else {
        return Ok(JsValue::undefined());
    };
    let receiver = match prop {
        SetProp::Id | SetProp::ClassName | SetProp::InnerHtml => Receiver::Element,
        SetProp::Data => Receiver::CharacterData,
        _ => Receiver::Any,
    };
    if let Err(fail) = check_receiver(&dom.doc, id, receiver) {
        drop(dom);
        return Err(fail.into_error(context));
    }
    dom.generation += 1;
    let connected = dom.doc.is_connected(id);
    let is_element = dom.doc.get(id).is_element();
    let mut attr_change = None;
    let mut children_change: Option<TreeEdit> = None;
    match prop {
        SetProp::TextContent if is_element => {
            let held = holds_sheet(&dom.doc, &dom.doc.children(id).collect::<Vec<_>>());
            replace_children_with_text(&mut dom, id, &text);
            children_change = (!held).then(|| (id, dom.doc.children(id).collect(), vec![SiblingGap::default()]));
        }
        SetProp::InnerHtml if is_element => {
            let held = holds_sheet(&dom.doc, &dom.doc.children(id).collect::<Vec<_>>());
            replace_children_with_html(&mut dom, id, &text);
            // A template's contents are not in the tree.
            let template = dom.doc.get(id).as_element().is_some_and(|e| e.template_contents.is_some());
            children_change = (!held).then(|| {
                if template { (id, Vec::new(), Vec::new()) } else { (id, dom.doc.children(id).collect(), vec![SiblingGap::default()]) }
            });
        }
        SetProp::InnerHtml => return Ok(JsValue::undefined()),
        SetProp::TextContent | SetProp::NodeValue | SetProp::Data => {
            // The DOM's "replace data": a record with the data before.
            let old = match &dom.doc.get(id).kind {
                NodeKind::Text(t) | NodeKind::Comment(t) | NodeKind::ProcessingInstruction { data: t, .. } => Some(t.clone()),
                _ => None,
            };
            if let Some(old) = old
                && dom.doc.mutations_observed()
            {
                dom.doc.log_mutation(TreeMutation::CharacterData { node: id, old });
            }
            set_data(&mut dom.doc, id, text);
            children_change = dom.doc.parent(id).map(|p| (p, Vec::new(), Vec::new()));
        }
        SetProp::Id | SetProp::ClassName => {
            let name = if matches!(prop, SetProp::Id) { "id" } else { "class" };
            if let Some(e) = dom.doc.get_mut(id).as_element_mut() {
                let old = e.attr(name).map(str::to_owned);
                attr_change = Some((name, old.clone()));
                e.set_attr(name, &text);
                dom.record_attr(id, name, None, old);
            }
        }
    }
    if connected {
        match (attr_change, children_change) {
            (Some((name, old)), _) => dom.note_attr(id, name, old),
            (None, Some((parent, inserted, removed))) => dom.note_children(parent, inserted, removed),
            // A sheet among the children replaced.
            (None, None) if is_element && matches!(prop, SetProp::TextContent | SetProp::InnerHtml) => dom.note_sheet_children(id),
            (None, None) => dom.note_tree(),
        }
    }
    Ok(JsValue::undefined())
}

#[derive(Clone, Trace, Finalize)]
enum MutMethod {
    AppendChild,
    InsertBefore,
    RemoveChild,
    ReplaceChild,
    Remove,
    SetAttribute,
    RemoveAttribute,
    ToggleAttribute,
    SetAttributeNs,
    RemoveAttributeNs,
    CreateElement,
    CreateElementNs,
    CreateTextNode,
    CreateComment,
    CreateDocumentFragment,
    CloneNode,
    Normalize,
    Append,
    Prepend,
    ReplaceChildren,
    Before,
    After,
    ReplaceWith,
    InsertAdjacentElement,
    InsertAdjacentText,
    InsertAdjacentHtml,
}

/// A node-or-string argument of `append` and friends, converted before
/// the borrow (a string conversion can run script).
enum NodeOrText {
    Node(DomNode),
    Text(String),
}

fn node_or_text_args(args: &[JsValue], context: &mut Context) -> JsResult<Vec<NodeOrText>> {
    let mut out = Vec::with_capacity(args.len());
    for (i, a) in args.iter().enumerate() {
        match arg_node(args, i, context) {
            Some(n) => out.push(NodeOrText::Node(n)),
            None => out.push(NodeOrText::Text(a.to_string(context)?.to_std_string_escaped())),
        }
    }
    Ok(out)
}

/// `insertAdjacent*` positions.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Adjacent {
    BeforeBegin,
    AfterBegin,
    BeforeEnd,
    AfterEnd,
}

fn adjacent_position(text: &str) -> Option<Adjacent> {
    match text.to_ascii_lowercase().as_str() {
        "beforebegin" => Some(Adjacent::BeforeBegin),
        "afterbegin" => Some(Adjacent::AfterBegin),
        "beforeend" => Some(Adjacent::BeforeEnd),
        "afterend" => Some(Adjacent::AfterEnd),
        _ => None,
    }
}

/// The node argument at `index`, which must be a node wrapper whose node
/// still exists.
fn node_arg(args: &[JsValue], index: usize, dom: &Dom) -> Result<NodeId, Fail> {
    arg_node_in(args, index, dom)
        .and_then(|n| n.resolve(&dom.doc))
        .ok_or_else(|| Fail::Type(format!("parameter {} is not of type 'Node'", index + 1)))
}

/// The DOM's pre-insert checks for putting `child` under `parent`, before
/// `reference` when given. Returns the reference to use (a node inserted
/// before itself goes before its next sibling).
fn check_insert(
    doc: &Document,
    parent: NodeId,
    child: NodeId,
    reference: Option<NodeId>,
) -> Result<Option<NodeId>, Fail> {
    if !matches!(doc.get(parent).kind, NodeKind::Document | NodeKind::Element(_) | NodeKind::DocumentFragment) {
        return Err(Fail::hierarchy("the parent cannot have children"));
    }
    if child == parent || doc.ancestors(parent).any(|a| a == child) {
        return Err(Fail::hierarchy("the new child contains the parent"));
    }
    if child == doc.root() {
        return Err(Fail::hierarchy("a document cannot be inserted"));
    }
    if let Some(r) = reference
        && doc.parent(r) != Some(parent)
    {
        return Err(Fail::Dom("NotFoundError", "the reference node is not a child of the parent".to_owned()));
    }
    if parent == doc.root() {
        match &doc.get(child).kind {
            NodeKind::Text(_) => return Err(Fail::hierarchy("a text node cannot be a child of the document")),
            NodeKind::Element(_) if doc.children(parent).any(|c| c != child && doc.get(c).is_element()) => {
                return Err(Fail::hierarchy("the document already has a document element"));
            }
            _ => {}
        }
    }
    Ok(if reference == Some(child) { doc.next_sibling(child) } else { reference })
}

/// The nodes an insertion puts in place of `child`: a fragment's
/// children (which leave it), else the node itself.
fn nodes_to_insert(doc: &Document, child: NodeId) -> Vec<NodeId> {
    if matches!(doc.get(child).kind, NodeKind::DocumentFragment) {
        doc.children(child).collect()
    } else {
        vec![child]
    }
}

/// Check and perform `insertBefore(child, reference)` on `parent`, where
/// `child` may be a fragment. Returns whether anything connected changed.
fn insert_node(doc: &mut Document, parent: NodeId, child: NodeId, reference: Option<NodeId>) -> Result<bool, Fail> {
    let nodes = nodes_to_insert(doc, child);
    let mut reference = check_insert(doc, parent, child, reference)?;
    let mut connected = false;
    for n in &nodes {
        check_insert(doc, parent, *n, reference)?;
    }
    if matches!(doc.get(child).kind, NodeKind::DocumentFragment) {
        take_fragment_children(doc, child, &nodes);
    } else {
        for &n in &nodes {
            connected |= doc.is_connected(n);
            if reference == Some(n) {
                reference = doc.next_sibling(n);
            }
            // Leaving its old parent is a record of its own.
            doc.detach(n);
        }
    }
    place(doc, parent, &nodes, reference);
    Ok(connected)
}

/// A fragment's children leave it for an insertion: one record for the
/// fragment (DOM "insert", step 4).
fn take_fragment_children(doc: &mut Document, fragment: NodeId, children: &[NodeId]) {
    doc.suppress_mutations();
    for &n in children {
        doc.detach(n);
    }
    doc.resume_mutations();
    if !children.is_empty() && doc.mutations_observed() {
        doc.log_mutation(TreeMutation::ChildList {
            parent: fragment,
            added: Vec::new(),
            removed: children.to_vec(),
            previous: None,
            next: None,
        });
    }
}

/// Put the detached `nodes` under `parent` before `reference` (at the end
/// without one), as the one record an insertion makes.
fn place(doc: &mut Document, parent: NodeId, nodes: &[NodeId], reference: Option<NodeId>) {
    if nodes.is_empty() {
        return;
    }
    let previous = match reference {
        Some(r) => doc.prev_sibling(r),
        None => doc.last_child(parent),
    };
    insert_quietly(doc, parent, nodes, reference);
    if doc.mutations_observed() {
        doc.log_mutation(TreeMutation::ChildList {
            parent,
            added: nodes.to_vec(),
            removed: Vec::new(),
            previous,
            next: reference,
        });
    }
}

/// Insert detached nodes without a record of their own (the caller logs
/// its operation's).
fn insert_quietly(doc: &mut Document, parent: NodeId, nodes: &[NodeId], reference: Option<NodeId>) {
    doc.suppress_mutations();
    for &n in nodes {
        match reference {
            Some(r) => doc.insert_before(r, n),
            None => doc.append_child(parent, n),
        }
    }
    doc.resume_mutations();
}

/// The DOM's "replace": `nodes` take the place of `old` under `parent`,
/// before `reference` (the sibling after `old` that is not one of them).
/// One record names `old` removed and the nodes added; a node that comes
/// from elsewhere leaves a record there. Returns whether a connected node
/// moved.
fn replace_node(doc: &mut Document, parent: NodeId, old: NodeId, nodes: &[NodeId], reference: Option<NodeId>) -> Result<bool, Fail> {
    for &n in nodes {
        check_insert(doc, parent, n, reference)?;
        for c in nodes_to_insert(doc, n) {
            check_insert(doc, parent, c, reference)?;
        }
    }
    let mut reference = reference;
    let single = match nodes {
        [one] if !matches!(doc.get(*one).kind, NodeKind::DocumentFragment) => Some(*one),
        _ => None,
    };
    let (flat, connected, previous, removed) = match single {
        // One node: `old` goes first, then the node is adopted.
        Some(one) => {
            let previous = doc.prev_sibling(old);
            doc.suppress_mutations();
            doc.detach(old);
            doc.resume_mutations();
            let connected = doc.is_connected(one);
            doc.detach(one);
            (vec![one], connected, previous, vec![old])
        }
        // Several: they are gathered first (`old` may be among them).
        None => {
            let (flat, connected) = gather(doc, nodes, &mut reference);
            if doc.parent(old) != Some(parent) {
                place(doc, parent, &flat, reference);
                return Ok(connected);
            }
            let previous = doc.prev_sibling(old);
            doc.suppress_mutations();
            doc.detach(old);
            doc.resume_mutations();
            (flat, connected, previous, vec![old])
        }
    };
    insert_quietly(doc, parent, &flat, reference);
    if doc.mutations_observed() {
        doc.log_mutation(TreeMutation::ChildList {
            parent,
            added: flat,
            removed,
            previous,
            next: reference,
        });
    }
    Ok(connected)
}

/// `normalize()` while a `MutationObserver` watches, as the DOM words it:
/// each text node takes the data of the text nodes that follow it (a
/// record of its data before), which are then removed (a record each);
/// empty ones are removed. Template contents are covered as
/// `Document::normalize` covers them.
fn normalize_observed(dom: &mut Dom, id: NodeId) {
    let mut roots = vec![id];
    while let Some(root) = roots.pop() {
        let nodes: Vec<NodeId> = dom.doc.descendants(root).collect();
        for n in nodes {
            if !dom.doc.contains(n) {
                continue;
            }
            if let Some(contents) = dom.doc.element(n).and_then(|e| e.template_contents) {
                roots.push(contents);
                continue;
            }
            // Removed by an earlier merge.
            if dom.doc.parent(n).is_none() {
                continue;
            }
            let Some(data) = dom.doc.get(n).as_text().map(str::to_owned) else { continue };
            if data.is_empty() {
                dom.discard(n);
                continue;
            }
            let mut following = Vec::new();
            let mut more = String::new();
            let mut next = dom.doc.next_sibling(n);
            while let Some(s) = next {
                let Some(text) = dom.doc.get(s).as_text() else { break };
                more.push_str(text);
                following.push(s);
                next = dom.doc.next_sibling(s);
            }
            if following.is_empty() {
                continue;
            }
            dom.doc.log_mutation(TreeMutation::CharacterData { node: n, old: data.clone() });
            set_data(&mut dom.doc, n, data + &more);
            for s in following {
                dom.discard(s);
            }
        }
    }
}

/// Take `nodes` out of where they are, as the DOM's "convert nodes into a
/// node" does when it gathers several in a fragment: each leaves its
/// parent (a record there), a fragment gives up its children (one record
/// for it). Returns them flattened in order, a node named twice at its
/// last place, and whether any was connected; `reference` moves past a
/// node that was it.
fn gather(doc: &mut Document, nodes: &[NodeId], reference: &mut Option<NodeId>) -> (Vec<NodeId>, bool) {
    let mut flat: Vec<NodeId> = Vec::new();
    let mut connected = false;
    for &n in nodes {
        if matches!(doc.get(n).kind, NodeKind::DocumentFragment) {
            let children: Vec<NodeId> = doc.children(n).collect();
            take_fragment_children(doc, n, &children);
            flat.extend(children);
        } else {
            connected |= doc.is_connected(n);
            if *reference == Some(n) {
                *reference = doc.next_sibling(n);
            }
            doc.detach(n);
            flat.retain(|x| *x != n);
            flat.push(n);
        }
    }
    (flat, connected)
}

/// Turn node-or-string arguments into nodes (strings become text nodes).
fn materialize(doc: &mut Document, items: &[NodeOrText]) -> Result<Vec<NodeId>, Fail> {
    let mut nodes = Vec::with_capacity(items.len());
    for item in items {
        nodes.push(match item {
            NodeOrText::Node(n) => n
                .resolve(doc)
                .ok_or_else(|| Fail::Type("parameter is not of type 'Node'".to_owned()))?,
            NodeOrText::Text(t) => doc.create_text(t.clone()),
        });
    }
    Ok(nodes)
}

/// Insert several nodes before `reference` under `parent`, as `append`,
/// `prepend`, `before` and `after` do. Returns whether anything
/// connected changed.
fn insert_all(doc: &mut Document, parent: NodeId, nodes: &[NodeId], reference: Option<NodeId>) -> Result<bool, Fail> {
    // One node goes in as itself; several as the fragment the DOM gathers
    // them in: all leave where they were, then one insertion places them.
    if let [one] = nodes {
        return insert_node(doc, parent, *one, reference);
    }
    for &n in nodes {
        check_insert(doc, parent, n, reference)?;
        for c in nodes_to_insert(doc, n) {
            check_insert(doc, parent, c, reference)?;
        }
    }
    let mut reference = reference;
    let (flat, connected) = gather(doc, nodes, &mut reference);
    place(doc, parent, &flat, reference);
    Ok(connected)
}

/// Whether removing these subtrees takes a stylesheet or the base URL
/// with it (`style`, `link`, `base`): then the change log records a plain
/// tree change, and the whole document is restyled.
fn holds_sheet(doc: &Document, nodes: &[NodeId]) -> bool {
    nodes.iter().any(|&n| {
        std::iter::once(n).chain(doc.descendants(n)).any(|d| {
            doc.element(d).is_some_and(|e| e.is_html() && matches!(&*e.name.local, "style" | "link" | "base"))
        })
    })
}

/// A parent whose children changed, what was placed under it, and where
/// the elements that left it were.
type TreeEdit = (NodeId, Vec<NodeId>, Vec<SiblingGap>);

/// The roots an insertion places, and the parents they leave with where
/// they were there.
type Placing = (Vec<NodeId>, Vec<(NodeId, Vec<SiblingGap>)>);

/// What inserting `nodes` will place, read before the insertion: the
/// roots (a fragment's children instead of the fragment) and the parents
/// they leave (moved nodes), for the change log.
fn placing(doc: &Document, nodes: &[NodeId]) -> Placing {
    let mut roots = Vec::new();
    for &n in nodes {
        if matches!(doc.get(n).kind, NodeKind::DocumentFragment) {
            roots.extend(doc.children(n));
        } else {
            roots.push(n);
        }
    }
    let mut olds: Vec<(NodeId, Vec<SiblingGap>)> = Vec::new();
    for &r in &roots {
        if let Some(p) = doc.parent(r) {
            let gap = sibling_gap(doc, r);
            match olds.iter_mut().find(|(q, _)| *q == p) {
                Some((_, gaps)) => gaps.extend(gap),
                None => olds.push((p, gap.into_iter().collect())),
            }
        }
    }
    (roots, olds)
}
/// The first sibling after `id` (or before, when `backwards`) that is
/// not among `nodes`: where `after`/`before` insert so a node listed
/// among its own arguments does not anchor the insertion.
fn viable_sibling(doc: &Document, id: NodeId, nodes: &[NodeId], backwards: bool) -> Option<NodeId> {
    let mut cur = if backwards { doc.prev_sibling(id) } else { doc.next_sibling(id) };
    while let Some(s) = cur {
        if !nodes.contains(&s) {
            return Some(s);
        }
        cur = if backwards { doc.prev_sibling(s) } else { doc.next_sibling(s) };
    }
    None
}

fn mutate_call(this: &JsValue, args: &[JsValue], method: &MutMethod, context: &mut Context) -> JsResult<JsValue> {
    // Each of these operations is `[CEReactions]`.
    crate::custom::with_reactions(context, |context| mutate_steps(this, args, method, context))
}

fn mutate_steps(this: &JsValue, args: &[JsValue], method: &MutMethod, context: &mut Context) -> JsResult<JsValue> {
    use MutMethod::*;
    let node = this_node(this, context)?;
    // String arguments are converted before the borrow: that can run script.
    let strings: Vec<String> = match method {
        SetAttribute => vec![
            args.get_or_undefined(0).to_string(context)?.to_std_string_escaped(),
            args.get_or_undefined(1).to_string(context)?.to_std_string_escaped(),
        ],
        SetAttributeNs => vec![
            namespace_arg(args, 0, context)?,
            args.get_or_undefined(1).to_string(context)?.to_std_string_escaped(),
            args.get_or_undefined(2).to_string(context)?.to_std_string_escaped(),
        ],
        RemoveAttributeNs | CreateElementNs => vec![
            namespace_arg(args, 0, context)?,
            args.get_or_undefined(1).to_string(context)?.to_std_string_escaped(),
        ],
        RemoveAttribute | ToggleAttribute | CreateElement | CreateTextNode | CreateComment => {
            vec![args.get_or_undefined(0).to_string(context)?.to_std_string_escaped()]
        }
        InsertAdjacentElement => vec![args.get_or_undefined(0).to_string(context)?.to_std_string_escaped()],
        InsertAdjacentText | InsertAdjacentHtml => vec![
            args.get_or_undefined(0).to_string(context)?.to_std_string_escaped(),
            args.get_or_undefined(1).to_string(context)?.to_std_string_escaped(),
        ],
        _ => Vec::new(),
    };
    let items = match method {
        Append | Prepend | ReplaceChildren | Before | After | ReplaceWith => node_or_text_args(args, context)?,
        _ => Vec::new(),
    };
    let force = match method {
        ToggleAttribute => args.get(1).filter(|v| !v.is_undefined()).map(JsValue::to_boolean),
        CloneNode => Some(args.get_or_undefined(0).to_boolean()),
        _ => None,
    };
    // A name with a custom element definition: its constructor makes the
    // element (DOM's "create an element", synchronously).
    if matches!(method, CreateElement) && node.id.is_none() {
        let name = strings[0].to_ascii_lowercase();
        if valid_element_name(&name)
            && let Some(element) = crate::custom::create_element(&name, context)?
        {
            return Ok(element);
        }
    }
    let shared = dom(context)?;
    let original = node.id;
    let result = {
        let mut dom = shared.borrow_mut();
        mutate(&mut dom, node, args, method, &strings, &items, force)
    };
    flush_images(context);
    crate::observers::drain(context);
    // A clone is made as DOM's "create an element" makes one without the
    // synchronous flag: an element with a definition is upgraded when the
    // operation ends, connected or not. The copy is of its original's
    // document: one made of what is in a `<template>`'s contents is of a
    // document with no browsing context, which has no definitions, and
    // stays as it is until it is put in the page.
    if let (CloneNode, Ok(Out::Node(Some(copy)))) = (method, &result) {
        let elements: Vec<NodeId> = {
            let dom = shared.borrow();
            let inert = original.is_some_and(|original|dom.doc.in_template_contents(original) || !dom.doc.in_page_document(original));
            if inert {
                Vec::new()
            } else {
                std::iter::once(*copy).chain(dom.doc.descendants(*copy)).filter(|&id| dom.doc.get(id).is_element()).collect()
            }
        };
        for element in elements {
            crate::custom::try_to_upgrade(element, context);
        }
    }
    match result {
        Ok(out) => finish(out, context),
        Err(fail) => Err(fail.into_error(context)),
    }
}

fn mutate(
    dom: &mut Dom,
    node: DomNode,
    args: &[JsValue],
    method: &MutMethod,
    strings: &[String],
    items: &[NodeOrText],
    force: Option<bool>,
) -> Result<Out, Fail> {
    use MutMethod::*;
    dom.generation += 1;
    // A node a document other than the page's creates is of that document.
    let other = node.id.filter(|d| dom.doc.contains(*d) && dom.doc.other_document(*d).is_some());
    if let (Some(owner), CreateElement | CreateElementNs | CreateTextNode | CreateComment | CreateDocumentFragment) = (other, method) {
        let made = match method {
            // DOM §4.5 `createElement`: lower-cased and in the HTML
            // namespace in an HTML document; as given otherwise, in the
            // HTML namespace only for `application/xhtml+xml`.
            CreateElement => {
                let meta = dom.doc.other_document(owner);
                let html = meta.is_some_and(|m| m.html);
                let xhtml = meta.is_some_and(|m| m.content_type == "application/xhtml+xml");
                let name = if html { strings[0].to_ascii_lowercase() } else { strings[0].clone() };
                if !valid_element_name(&name) {
                    return Err(Fail::Dom("InvalidCharacterError", format!("'{}' is not a valid element name", strings[0])));
                }
                if html || xhtml { dom.doc.create_html_element(&name) } else { dom.doc.create_element_ns("", &name) }
            }
            CreateElementNs => {
                let qualified = &strings[1];
                let local = qualified.rsplit(':').next().unwrap_or(qualified);
                if !valid_element_name(local) || qualified.starts_with(':') || qualified.ends_with(':') {
                    return Err(Fail::Dom("InvalidCharacterError", format!("'{qualified}' is not a valid element name")));
                }
                if qualified.contains(':') && strings[0].is_empty() {
                    return Err(Fail::Dom("NamespaceError", "a prefix needs a namespace".to_owned()));
                }
                dom.doc.create_element_ns(&strings[0], qualified)
            }
            CreateTextNode => dom.doc.create_text(strings[0].clone()),
            CreateComment => dom.doc.create_node(NodeKind::Comment(strings[0].clone())),
            _ => dom.doc.create_node(NodeKind::DocumentFragment),
        };
        dom.doc.adopt_subtree(made, owner);
        return Ok(Out::Node(Some(made)));
    }
    // Creating a detached node changes nothing the tab can see.
    match method {
        CreateElement => {
            let name = strings[0].to_ascii_lowercase();
            if !valid_element_name(&name) {
                return Err(Fail::Dom("InvalidCharacterError", format!("'{}' is not a valid element name", strings[0])));
            }
            return Ok(Out::Node(Some(dom.doc.create_html_element(&name))));
        }
        CreateElementNs => {
            let qualified = &strings[1];
            let local = qualified.rsplit(':').next().unwrap_or(qualified);
            if !valid_element_name(local) || qualified.starts_with(':') || qualified.ends_with(':') {
                return Err(Fail::Dom("InvalidCharacterError", format!("'{qualified}' is not a valid element name")));
            }
            if qualified.contains(':') && strings[0].is_empty() {
                return Err(Fail::Dom("NamespaceError", "a prefix needs a namespace".to_owned()));
            }
            return Ok(Out::Node(Some(dom.doc.create_element_ns(&strings[0], qualified))));
        }
        CreateTextNode => return Ok(Out::Node(Some(dom.doc.create_text(strings[0].clone())))),
        CreateComment => return Ok(Out::Node(Some(dom.doc.create_node(NodeKind::Comment(strings[0].clone()))))),
        CreateDocumentFragment => return Ok(Out::Node(Some(dom.doc.create_node(NodeKind::DocumentFragment)))),
        _ => {}
    }
    let Some(id) = node.resolve(&dom.doc) else {
        return Err(Fail::hierarchy("the node is gone"));
    };
    let receiver = match method {
        SetAttribute | RemoveAttribute | ToggleAttribute | SetAttributeNs | RemoveAttributeNs | InsertAdjacentElement
        | InsertAdjacentText | InsertAdjacentHtml => Receiver::Element,
        Remove | Before | After | ReplaceWith => Receiver::ChildNode,
        Append | Prepend | ReplaceChildren => Receiver::ParentNode,
        _ => Receiver::Any,
    };
    check_receiver(&dom.doc, id, receiver)?;
    let mut connected = dom.doc.is_connected(id);
    // An attribute method's attribute and its value before, for the log.
    let mut attr_change: Option<(String, Option<String>)> = None;
    // The attribute method changed nothing (a removal of an absent
    // attribute, a forced toggle that keeps the state).
    let mut attr_noop = false;
    let mut attr_namespaced = false;
    // The attribute's local name and namespace, for the mutation record.
    let mut attr_record: Option<(String, Option<String>)> = None;
    // The parents whose children changed and what was placed under each;
    // a removed stylesheet makes it a plain tree change.
    let mut tree_changes: Vec<TreeEdit> = Vec::new();
    let mut sheet_removed = false;
    // `gone`: where the elements the insertion replaces were.
    let placed = |tree_changes: &mut Vec<TreeEdit>, parent: NodeId, (roots, olds): Placing, gone: Vec<SiblingGap>| {
        tree_changes.extend(olds.into_iter().map(|(p, gaps)| (p, Vec::new(), gaps)));
        tree_changes.push((parent, roots, gone));
    };
    let out = match method {
        AppendChild | InsertBefore => {
            let child = node_arg(args, 0, dom)?;
            let reference = match method {
                InsertBefore if !args.get_or_undefined(1).is_null_or_undefined() => Some(node_arg(args, 1, dom)?),
                _ => None,
            };
            let placing = placing(&dom.doc, &[child]);
            connected |= insert_node(&mut dom.doc, id, child, reference)?;
            placed(&mut tree_changes, id, placing, Vec::new());
            Out::Node(Some(child))
        }
        ReplaceChild => {
            let new = node_arg(args, 0, dom)?;
            let old = node_arg(args, 1, dom)?;
            if dom.doc.parent(old) != Some(id) {
                return Err(Fail::Dom("NotFoundError", "the node to be replaced is not a child of this node".to_owned()));
            }
            check_insert(&dom.doc, id, new, Some(old))?;
            // `new` goes where `old` was: before the node after `old`
            // (which may be `new` itself, moving up).
            let reference = viable_sibling(&dom.doc, old, &[new], false);
            let placing = placing(&dom.doc, &[new]);
            sheet_removed |= holds_sheet(&dom.doc, &[old]);
            let gone = sibling_gap(&dom.doc, old).into_iter().collect();
            connected |= replace_node(&mut dom.doc, id, old, &[new], reference)?;
            placed(&mut tree_changes, id, placing, gone);
            Out::Node(Some(old))
        }
        RemoveChild => {
            let child = node_arg(args, 0, dom)?;
            if dom.doc.parent(child) != Some(id) {
                return Err(Fail::Dom("NotFoundError", "the node to be removed is not a child of this node".to_owned()));
            }
            // Returned to the caller, so it is held and stays in the arena.
            sheet_removed |= holds_sheet(&dom.doc, &[child]);
            let gone = sibling_gap(&dom.doc, child).into_iter().collect();
            dom.doc.detach(child);
            tree_changes.push((id, Vec::new(), gone));
            Out::Node(Some(child))
        }
        Remove => {
            let parent = dom.doc.parent(id);
            sheet_removed |= holds_sheet(&dom.doc, &[id]);
            let gone = sibling_gap(&dom.doc, id).into_iter().collect();
            dom.doc.detach(id);
            tree_changes.extend(parent.map(|p| (p, Vec::new(), gone)));
            Out::Value(JsValue::undefined())
        }
        CloneNode => {
            // The copy is detached: nothing visible changed.
            connected = false;
            Out::Node(Some(dom.doc.clone_subtree(id, force.unwrap_or(false))))
        }
        Normalize => {
            if dom.doc.mutations_observed() {
                normalize_observed(dom, id);
            } else {
                dom.doc.normalize(id);
            }
            Out::Value(JsValue::undefined())
        }
        Append | Prepend => {
            let nodes = materialize(&mut dom.doc, items)?;
            let reference = if matches!(method, Prepend) { dom.doc.first_child(id) } else { None };
            let placing = placing(&dom.doc, &nodes);
            connected |= insert_all(&mut dom.doc, id, &nodes, reference)?;
            placed(&mut tree_changes, id, placing, Vec::new());
            Out::Value(JsValue::undefined())
        }
        ReplaceChildren => {
            let nodes = materialize(&mut dom.doc, items)?;
            for n in &nodes {
                check_insert(&dom.doc, id, *n, None)?;
            }
            let leaving: Vec<NodeId> = dom.doc.children(id).filter(|c| !nodes.contains(c)).collect();
            sheet_removed |= holds_sheet(&dom.doc, &leaving);
            let placing = placing(&dom.doc, &nodes);
            // The DOM's "replace all". Several nodes are gathered first
            // (each leaves where it was, this parent included); one node
            // stays put until the old children have gone.
            let single = match nodes.as_slice() {
                [one] if !matches!(dom.doc.get(*one).kind, NodeKind::DocumentFragment) => Some(*one),
                _ => None,
            };
            let mut flat = Vec::new();
            if single.is_none() {
                let mut no_reference = None;
                let (gathered, moved) = gather(&mut dom.doc, &nodes, &mut no_reference);
                flat = gathered;
                connected |= moved;
            }
            let children: Vec<NodeId> = dom.doc.children(id).collect();
            dom.doc.suppress_mutations();
            for &c in &children {
                if single == Some(c) {
                    dom.doc.detach(c);
                } else {
                    dom.discard(c);
                }
            }
            dom.doc.resume_mutations();
            if let Some(one) = single {
                connected |= dom.doc.is_connected(one);
                dom.doc.detach(one);
                flat.push(one);
            }
            insert_quietly(&mut dom.doc, id, &flat, None);
            log_replace_all(&mut dom.doc, id, flat, children);
            placed(&mut tree_changes, id, placing, vec![SiblingGap::default()]);
            Out::Value(JsValue::undefined())
        }
        Before | After | ReplaceWith => {
            let Some(parent) = dom.doc.parent(id) else {
                return Ok(Out::Value(JsValue::undefined()));
            };
            let nodes = materialize(&mut dom.doc, items)?;
            let reference = match method {
                Before => viable_sibling(&dom.doc, id, &nodes, true)
                    .map_or(dom.doc.first_child(parent), |s| dom.doc.next_sibling(s)),
                _ => viable_sibling(&dom.doc, id, &nodes, false),
            };
            let placing = placing(&dom.doc, &nodes);
            let mut gone = Vec::new();
            if matches!(method, ReplaceWith) {
                gone.extend(sibling_gap(&dom.doc, id));
                sheet_removed |= !nodes.contains(&id) && holds_sheet(&dom.doc, &[id]);
                if nodes.is_empty() {
                    // Replaced by nothing: a removal.
                    dom.doc.detach(id);
                } else {
                    connected |= replace_node(&mut dom.doc, parent, id, &nodes, reference)?;
                }
            } else {
                connected |= insert_all(&mut dom.doc, parent, &nodes, reference)?;
            }
            placed(&mut tree_changes, parent, placing, gone);
            Out::Value(JsValue::undefined())
        }
        InsertAdjacentElement | InsertAdjacentText | InsertAdjacentHtml => {
            let Some(position) = adjacent_position(&strings[0]) else {
                return Err(Fail::Dom("SyntaxError", format!("'{}' is not one of the insert positions", strings[0])));
            };
            let outside = matches!(position, Adjacent::BeforeBegin | Adjacent::AfterEnd);
            let parent = if outside { dom.doc.parent(id) } else { Some(id) };
            let Some(parent) = parent else {
                return match method {
                    InsertAdjacentElement => Ok(Out::Value(JsValue::null())),
                    InsertAdjacentText => Ok(Out::Value(JsValue::undefined())),
                    _ => Err(Fail::Dom("NoModificationAllowedError", "the element has no parent".to_owned())),
                };
            };
            let reference = match position {
                Adjacent::BeforeBegin => Some(id),
                Adjacent::AfterBegin => dom.doc.first_child(id),
                Adjacent::BeforeEnd => None,
                Adjacent::AfterEnd => dom.doc.next_sibling(id),
            };
            let nodes: Vec<NodeId> = match method {
                InsertAdjacentElement => vec![node_arg(args, 1, dom)?],
                InsertAdjacentText => vec![dom.doc.create_text(strings[1].clone())],
                _ => dom.doc.parse_fragment(parent, &strings[1]),
            };
            let placing = placing(&dom.doc, &nodes);
            connected |= insert_all(&mut dom.doc, parent, &nodes, reference)?;
            placed(&mut tree_changes, parent, placing, Vec::new());
            match method {
                InsertAdjacentElement => Out::Node(nodes.first().copied()),
                _ => Out::Value(JsValue::undefined()),
            }
        }
        SetAttributeNs | RemoveAttributeNs => {
            let Some(e) = dom.doc.get_mut(id).as_element_mut() else {
                return Ok(Out::Value(JsValue::undefined()));
            };
            let (ns, qualified) = (&strings[0], &strings[1]);
            let local = qualified.rsplit(':').next().unwrap_or(qualified);
            attr_change = Some((local.to_ascii_lowercase(), e.attr_ns(ns, qualified).map(str::to_owned)));
            // Only attributes in no namespace are the image's.
            attr_namespaced = !ns.is_empty();
            attr_record = Some((local.to_owned(), (!ns.is_empty()).then(|| ns.clone())));
            match method {
                SetAttributeNs => {
                    let local = qualified.rsplit(':').next().unwrap_or(qualified);
                    if !valid_attribute_name(local) || qualified.starts_with(':') || qualified.ends_with(':') {
                        return Err(Fail::Dom("InvalidCharacterError", format!("'{qualified}' is not a valid attribute name")));
                    }
                    if qualified.contains(':') && ns.is_empty() {
                        return Err(Fail::Dom("NamespaceError", "a prefix needs a namespace".to_owned()));
                    }
                    e.set_attr_ns(ns, qualified, &strings[2]);
                }
                _ => {
                    attr_noop = e.attr_ns(ns, qualified).is_none();
                    connected &= !attr_noop;
                    e.remove_attr_ns(ns, qualified);
                }
            }
            Out::Value(JsValue::undefined())
        }
        SetAttribute | RemoveAttribute | ToggleAttribute => {
            let Some(e) = dom.doc.get_mut(id).as_element_mut() else {
                return Ok(Out::Value(JsValue::undefined()));
            };
            let name = if e.is_html() { strings[0].to_ascii_lowercase() } else { strings[0].clone() };
            if !matches!(method, RemoveAttribute) && !valid_attribute_name(&name) {
                return Err(Fail::Dom("InvalidCharacterError", format!("'{}' is not a valid attribute name", strings[0])));
            }
            attr_change = Some((name.to_ascii_lowercase(), e.attr(&name).map(str::to_owned)));
            attr_record = Some((name.clone(), None));
            match method {
                SetAttribute => {
                    e.set_attr(&name, &strings[1]);
                    Out::Value(JsValue::undefined())
                }
                RemoveAttribute => {
                    attr_noop = e.attr(&name).is_none();
                    connected &= !attr_noop;
                    e.remove_attr(&name);
                    Out::Value(JsValue::undefined())
                }
                _ => {
                    let present = e.attr(&name).is_some();
                    let keep = match (present, force) {
                        (true, Some(true)) | (false, Some(false)) => {
                            connected = false;
                            attr_noop = true;
                            present
                        }
                        (true, _) => {
                            e.remove_attr(&name);
                            false
                        }
                        (false, _) => {
                            e.set_attr(&name, "");
                            true
                        }
                    };
                    Out::Value(keep.into())
                }
            }
        }
        CreateElement | CreateElementNs | CreateTextNode | CreateComment | CreateDocumentFragment => {
            unreachable!("handled above")
        }
    };
    // Connected or not, an `<img>` reacts to its attributes and those of
    // its `<picture>`'s sources ("Working sites first" 6m).
    if let Some((name, _)) = &attr_change
        && !attr_noop
        && !attr_namespaced
    {
        dom.doc.note_image_attribute(id, name);
        dom.doc.note_media_attribute(id, name);
        // And the form controls to theirs ("Working sites first" line 8).
        let old = attr_change.as_ref().and_then(|(_, o)| o.clone());
        dom.doc.note_form_attribute(id, name, old.as_deref());
        // A `<meta name=referrer>`'s `name` or `content` changed.
        if matches!(name.as_str(), "name" | "content") {
            dom.doc.meta_referrer(id);
        }
        // A `<base>`'s `href`: the document base URL.
        dom.doc.note_base_attribute(id, name);
        // A `style` is parsed with the base of now; a `<link>` processed.
        if name == "style" {
            dom.doc.note_style_attribute(id);
        }
        dom.doc.note_link_attribute(id, name);
    }
    if let (Some((_, old)), Some((local, namespace))) = (&attr_change, &attr_record)
        && !attr_noop
    {
        dom.record_attr(id, local, namespace.as_deref(), old.clone());
    }
    if connected {
        match attr_change {
            Some((name, old)) => dom.note_attr(id, &name, old),
            None if !tree_changes.is_empty() && !sheet_removed => {
                for (parent, inserted, removed) in tree_changes {
                    if dom.doc.is_connected(parent) {
                        dom.note_children(parent, inserted, removed);
                    }
                }
            }
            // A removal that took a sheet with it: the parents it changed.
            None if !tree_changes.is_empty() => {
                for (parent, ..) in tree_changes {
                    if dom.doc.is_connected(parent) {
                        dom.note_sheet_children(parent);
                    }
                }
            }
            None => dom.note_tree(),
        }
    }
    Ok(out)
}

// ----- lookups: selectors, ids, classes, tags -----

#[derive(Clone, Trace, Finalize)]
enum QueryMethod {
    QuerySelector,
    QuerySelectorAll,
    Matches,
    Closest,
    GetElementById,
    GetElementsByClassName,
    GetElementsByTagName,
    GetElementsByName,
}

fn query_call(this: &JsValue, args: &[JsValue], method: &QueryMethod, context: &mut Context) -> JsResult<JsValue> {
    let node = this_node(this, context)?;
    if args.is_empty() && matches!(method, QueryMethod::GetElementsByName) {
        return Err(JsNativeError::typ()
            .with_message("Failed to execute 'getElementsByName' on 'Document': 1 argument required, but only 0 present.")
            .into());
    }
    let arg = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    let shared = dom(context)?;
    let result = {
        let mut dom = shared.borrow_mut();
        query(&mut dom, &node, method, &arg)
    };
    match result {
        Ok(out) => finish(out, context),
        Err(fail) => Err(fail.into_error(context)),
    }
}

fn query(dom: &mut Dom, node: &DomNode, method: &QueryMethod, arg: &str) -> Result<Out, Fail> {
    use QueryMethod::*;
    let Some(id) = node.resolve(&dom.doc) else {
        return Ok(match method {
            Matches => Out::Value(false.into()),
            QuerySelectorAll => Out::Nodes(Vec::new()),
            GetElementsByClassName => Out::Live(CollectionKind::ByClass(node.clone(), arg.to_owned())),
            GetElementsByTagName => Out::Live(CollectionKind::ByTag(node.clone(), arg.to_owned())),
            GetElementsByName => Out::Live(CollectionKind::ByName(arg.to_owned())),
            _ => Out::Value(JsValue::null()),
        });
    };
    let receiver = match method {
        Matches | Closest => Receiver::Element,
        GetElementById | GetElementsByName => Receiver::Document,
        _ => Receiver::ParentNode,
    };
    check_receiver(&dom.doc, id, receiver)?;
    match method {
        QuerySelector | QuerySelectorAll | Matches | Closest => {
            let dom = &mut *dom;
            let (doc, states, cache) = (&dom.doc, &dom.states, &mut dom.selectors);
            let Some(list) = cached_selector(cache, arg) else {
                return Err(Fail::Dom("SyntaxError", format!("'{arg}' is not a valid selector")));
            };
            Ok(match method {
                QuerySelector => Out::Node(query_selector(list, doc, id, states, true).into_iter().next()),
                QuerySelectorAll => Out::Nodes(query_selector(list, doc, id, states, false)),
                Matches => Out::Value((doc.get(id).is_element() && element_matches(list, doc, id, states)).into()),
                _ => Out::Node(
                    std::iter::once(id)
                        .chain(doc.ancestors(id))
                        .find(|&a| doc.get(a).is_element() && element_matches(list, doc, a, states)),
                ),
            })
        }
        GetElementById => Ok(Out::Node(
            dom.doc
                .descendants(id)
                .find(|&n| dom.doc.element(n).is_some_and(|e| e.id() == Some(arg))),
        )),
        GetElementsByClassName => Ok(Out::Live(CollectionKind::ByClass(node.clone(), arg.to_owned()))),
        GetElementsByTagName => Ok(Out::Live(CollectionKind::ByTag(node.clone(), arg.to_owned()))),
        GetElementsByName => Ok(Out::Live(CollectionKind::ByName(arg.to_owned()))),
    }
}

/// `getElementsByTagNameNS(namespace, localName)`, `*` for either.
fn get_elements_by_tag_name_ns(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let node = this_node(this, context)?;
    let ns = namespace_arg(args, 0, context)?;
    let local = args.get_or_undefined(1).to_string(context)?.to_std_string_escaped();
    collection_proxy(CollectionKind::ByTagNs(node, ns, local), context)
}

// ----- live collections (NodeList, HTMLCollection) -----

/// What a collection holds. The live kinds are recomputed whenever the
/// arena changed since they were last read.
#[derive(Debug, Clone)]
pub(crate) enum CollectionKind {
    /// A form's `elements` (its listed elements but image buttons).
    FormElements(DomNode),
    /// A select's `options`: its list of options.
    SelectOptions(DomNode),
    /// `document.forms`.
    Forms,
    /// One of a document's element lists (`platform::DOCUMENT_LISTS`).
    DocumentList(DomNode, u8),
    ChildNodes(DomNode),
    Children(DomNode),
    ByClass(DomNode, String),
    ByTag(DomNode, String),
    ByTagNs(DomNode, String, String),
    Static(Vec<NodeId>),
    /// `document.getElementsByName`: the document's HTML elements with
    /// this `name`, a live `NodeList`.
    ByName(String),
    /// The window's named objects with this name (`window[name]` when
    /// several elements have it).
    WindowNamed(String),
    /// A collection an element interface has (`members.rs`): a table's
    /// rows, a control's labels and the like.
    Special(DomNode, crate::members::Special),
    /// A `RadioNodeList`: the members of a form's `elements`, of a
    /// fieldset's, or a form's images, whose `id` or `name` is this.
    Radio(DomNode, RadioSource, String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RadioSource {
    Form,
    Fieldset,
    FormImages,
}

impl CollectionKind {
    /// A `NodeList` (no named properties), not an `HTMLCollection`.
    fn is_node_list(&self) -> bool {
        matches!(
            self,
            CollectionKind::ChildNodes(_)
                | CollectionKind::Static(_)
                | CollectionKind::ByName(_)
                | CollectionKind::Special(_, crate::members::Special::Labels)
                | CollectionKind::Radio(..)
        )
    }

    /// An `HTMLFormControlsCollection`.
    fn is_form_controls(&self) -> bool {
        matches!(self, CollectionKind::FormElements(_) | CollectionKind::Special(_, crate::members::Special::FieldsetElements))
    }
}

/// Whether `e` answers to `name` in a collection: its `id`, or an HTML
/// element's `name`.
fn answers_to(e: &browser_dom::Element, name: &str) -> bool {
    e.id() == Some(name) || (e.is_html() && e.attr("name") == Some(name))
}

/// The target behind a collection proxy.
#[derive(Debug, Trace, Finalize, JsData)]
struct CollectionTarget {
    #[unsafe_ignore_trace]
    kind: CollectionKind,
    /// Members as of `Dom::generation`.
    #[unsafe_ignore_trace]
    cache: RefCell<Option<(u64, Vec<NodeId>)>>,
    /// The proxy scripts hold: an assignment whose receiver is it is one
    /// to the collection itself.
    proxy: boa_gc::GcRefCell<Option<JsObject>>,
}

/// The members of a collection, in document order.
fn collection_members(dom: &Dom, kind: &CollectionKind) -> Vec<NodeId> {
    let doc = &dom.doc;
    let root = |n: &DomNode| n.resolve(doc);
    match kind {
        CollectionKind::FormElements(n) => root(n).map(|id| doc.form_elements(id)).unwrap_or_default(),
        CollectionKind::SelectOptions(n) => root(n).map(|id| doc.list_of_options(id)).unwrap_or_default(),
        CollectionKind::Forms => doc
            .descendants(doc.root())
            .filter(|&d| doc.element(d).is_some_and(|e| e.is_html() && &*e.name.local == "form"))
            .collect(),
        CollectionKind::DocumentList(n, list) => root(n)
            .map(|id| doc.descendants(id).filter(|&d| doc.element(d).is_some_and(|e| crate::platform::in_document_list(*list, e))).collect())
            .unwrap_or_default(),
        CollectionKind::Static(ids) => ids.iter().copied().filter(|&i| doc.contains(i)).collect(),
        CollectionKind::ChildNodes(n) => root(n).map(|id| doc.children(id).collect()).unwrap_or_default(),
        CollectionKind::Children(n) => root(n)
            .map(|id| doc.children(id).filter(|&c| doc.get(c).is_element()).collect())
            .unwrap_or_default(),
        CollectionKind::ByClass(n, names) => {
            let wanted: Vec<&str> = names.split_ascii_whitespace().collect();
            if wanted.is_empty() {
                return Vec::new();
            }
            root(n)
                .map(|id| {
                    doc.descendants(id)
                        .filter(|&d| {
                            doc.element(d).is_some_and(|e| {
                                let classes: Vec<&str> = e.classes().collect();
                                wanted.iter().all(|w| classes.contains(w))
                            })
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
        CollectionKind::ByTag(n, name) => {
            let lower = name.to_ascii_lowercase();
            root(n)
                .map(|id| {
                    doc.descendants(id)
                        .filter(|&d| {
                            doc.element(d).is_some_and(|e| {
                                name == "*" || if e.is_html() { *e.name.local == *lower } else { element_name(e) == *name }
                            })
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
        CollectionKind::ByTagNs(n, ns, local) => root(n)
            .map(|id| {
                doc.descendants(id)
                    .filter(|&d| {
                        doc.element(d).is_some_and(|e| {
                            (ns == "*" || *e.name.ns == **ns) && (local == "*" || *e.name.local == **local)
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
        CollectionKind::ByName(name) => doc
            .descendants(doc.root())
            .filter(|&d| doc.element(d).is_some_and(|e| e.is_html() && e.attr("name") == Some(name.as_str())))
            .collect(),
        CollectionKind::WindowNamed(name) => window_named(doc, name),
        CollectionKind::Special(n, which) => root(n).map(|id| crate::members::special_members(doc, id, *which)).unwrap_or_default(),
        CollectionKind::Radio(n, source, name) => root(n)
            .map(|id| match source {
                RadioSource::Form => doc.form_elements(id),
                RadioSource::Fieldset => crate::members::special_members(doc, id, crate::members::Special::FieldsetElements),
                RadioSource::FormImages => doc.form_images(id),
            })
            .unwrap_or_default()
            .into_iter()
            .filter(|&m| doc.element(m).is_some_and(|e| answers_to(e, name)))
            .collect(),
    }
}

/// The names an element is a named object of the window under (HTML
/// §7.2.2.3): an HTML element's `id`, and the `name` of an `embed`,
/// `form`, `img` or `object` element.
fn names_of(e: &browser_dom::Element) -> impl Iterator<Item = &str> {
    let named = e.is_html() && matches!(&*e.name.local, "embed" | "form" | "img" | "object");
    let id = e.is_html().then(|| e.id()).flatten();
    [named.then(|| e.attr("name")).flatten(), id].into_iter().flatten().filter(|n| !n.is_empty())
}

/// The window's named objects called `name`, in tree order.
fn window_named(doc: &Document, name: &str) -> Vec<NodeId> {
    if name.is_empty() {
        return Vec::new();
    }
    doc.descendants(doc.root())
        .filter(|&d| doc.element(d).is_some_and(|e| names_of(e).any(|n| n == name)))
        .collect()
}

/// The window's named objects called `name` through the per-generation
/// map.
fn window_named_cached(dom: &mut Dom, name: &str) -> Vec<NodeId> {
    if dom.named.as_ref().is_none_or(|(g, _)| *g != dom.generation) {
        let mut map: HashMap<String, Vec<NodeId>> = HashMap::new();
        for d in dom.doc.descendants(dom.doc.root()) {
            let Some(e) = dom.doc.element(d) else { continue };
            for n in names_of(e) {
                let ids = map.entry(n.to_owned()).or_default();
                if ids.last() != Some(&d) {
                    ids.push(d);
                }
            }
        }
        dom.named = Some((dom.generation, map));
    }
    dom.named.as_ref().and_then(|(_, m)| m.get(name).cloned()).unwrap_or_default()
}

/// Every name the window's named objects answer to, in tree order, once
/// each (the supported property names).
fn window_names(doc: &Document) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for d in doc.descendants(doc.root()) {
        let Some(e) = doc.element(d) else { continue };
        for n in names_of(e) {
            if !names.iter().any(|x| x == n) {
                names.push(n.to_owned());
            }
        }
    }
    names
}

/// `Reflect`'s functions as the realm made them, for the window's named
/// properties object to fall back on whatever a page does to `Reflect`.
#[derive(Debug, Clone, Trace, Finalize)]
pub(crate) struct ReflectFns {
    pub(crate) get: JsObject,
    pub(crate) has: JsObject,
    pub(crate) descriptor: JsObject,
    pub(crate) own_keys: JsObject,
    pub(crate) set: JsObject,
    pub(crate) define: JsObject,
    pub(crate) delete: JsObject,
}

/// Put the window's named properties object (HTML §7.2.2.3) between the
/// global object and its prototype: a name no real global or script
/// variable has reads as the element (or the collection of elements)
/// with that `id`, or that `name` for `embed`, `form`, `img`, `object`.
/// Defining or deleting on it fails, as for the interface's object.
pub(crate) fn register_window_named_properties(context: &mut Context) -> JsResult<()> {
    let global = context.global_object();
    let reflect = global.get(js_string!("Reflect"), context)?;
    let reflect = reflect.as_object().ok_or_else(|| JsNativeError::typ().with_message("no Reflect"))?;
    let function = |name: &str, context: &mut Context| -> JsResult<JsObject> {
        reflect
            .get(JsString::from(name), context)?
            .as_object()
            .ok_or_else(|| JsNativeError::typ().with_message("no Reflect function").into())
    };
    let fns = ReflectFns {
        get: function("get", context)?,
        has: function("has", context)?,
        descriptor: function("getOwnPropertyDescriptor", context)?,
        own_keys: function("ownKeys", context)?,
        set: function("set", context)?,
        define: function("defineProperty", context)?,
        delete: function("deleteProperty", context)?,
    };
    dom(context)?.borrow_mut().reflect = Some(fns);
    let target = JsObject::with_null_proto();
    // Under it, EventTarget.prototype (window is an event target).
    let under = context.get_global_class::<crate::events::EventTargetClass>().map(|c| c.prototype()).or_else(|| global.prototype());
    target.set_prototype(under);
    let proxy = JsProxy::builder(target)
        .get(named_get)
        .has(named_has)
        .get_own_property_descriptor(named_descriptor)
        .own_keys(named_keys)
        .define_property(|_, _, _| Ok(false.into()))
        .delete_property(|_, _, _| Ok(false.into()))
        .build(context)?;
    global.set_prototype(Some(proxy.into()));
    Ok(())
}

/// The named object a trap's key stands for, if any: the element, or a
/// live collection when several have the name.
fn named_value(args: &[JsValue], context: &mut Context) -> JsResult<Option<JsValue>> {
    let key = args.get_or_undefined(1);
    if key.is_symbol() {
        return Ok(None);
    }
    let name = key.to_string(context)?.to_std_string_escaped();
    let found = window_named_cached(&mut dom(context)?.borrow_mut(), &name);
    Ok(match found.as_slice() {
        [] => None,
        [one] => Some(wrap(*one, context)?),
        _ => Some(collection_proxy(CollectionKind::WindowNamed(name), context)?),
    })
}

pub(crate) fn reflect_fns(context: &mut Context) -> JsResult<ReflectFns> {
    dom(context)?.borrow().reflect.clone().ok_or_else(|| JsNativeError::typ().with_message("no Reflect").into())
}

fn named_get(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let Some(v) = named_value(args, context)? {
        return Ok(v);
    }
    reflect_fns(context)?.get.call(&JsValue::undefined(), args, context)
}

fn named_has(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if named_value(args, context)?.is_some() {
        return Ok(true.into());
    }
    reflect_fns(context)?.has.call(&JsValue::undefined(), &args[..args.len().min(2)], context)
}

fn named_descriptor(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let fns = reflect_fns(context)?;
    if let Some(value) = named_value(args, context)? {
        let desc = ObjectInitializer::new(context)
            .property(js_string!("value"), value, Attribute::all())
            .property(js_string!("writable"), true, Attribute::all())
            .property(js_string!("enumerable"), false, Attribute::all())
            .property(js_string!("configurable"), true, Attribute::all())
            .build();
        return Ok(desc.into());
    }
    fns.descriptor.call(&JsValue::undefined(), &args[..args.len().min(2)], context)
}

fn named_keys(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let fns = reflect_fns(context)?;
    let names = window_names(&dom(context)?.borrow().doc);
    let own = fns.own_keys.call(&JsValue::undefined(), &args[..args.len().min(1)], context)?;
    let own = own.as_object().ok_or_else(illegal_invocation)?.clone();
    let len = own.get(js_string!("length"), context)?.to_length(context)?;
    let mut keys: Vec<JsValue> = names.into_iter().map(|n| JsValue::from(JsString::from(n.as_str()))).collect();
    for i in 0..len {
        keys.push(own.get(i, context)?);
    }
    Ok(JsArray::from_iter(keys, context).into())
}

/// A `NodeList` or `HTMLCollection`: a `Proxy` whose indexed reads and
/// `length` come from the document at the time of the read.
pub(crate) fn collection_proxy(kind: CollectionKind, context: &mut Context) -> JsResult<JsValue> {
    let own = dom(context)?.borrow().collection_protos.clone().map(|[controls, options, radio]| match kind {
        _ if kind.is_form_controls() => Some(controls),
        CollectionKind::SelectOptions(_) => Some(options),
        CollectionKind::Radio(..) => Some(radio),
        _ => None,
    });
    let proto = match own.flatten() {
        Some(proto) => proto,
        None if kind.is_node_list() => prototype_of::<NodeListClass>(context)?,
        None => prototype_of::<HtmlCollectionClass>(context)?,
    };
    let target = JsObject::from_proto_and_data(
        proto,
        CollectionTarget {
            kind,
            cache: RefCell::new(None),
            proxy: boa_gc::GcRefCell::new(None),
        },
    );
    let proxy: JsObject = JsProxy::builder(target.clone())
        .get(collection_get)
        .has(collection_has)
        .own_keys(collection_keys)
        .get_own_property_descriptor(collection_descriptor)
        .set(collection_set)
        .define_property(collection_define)
        .delete_property(collection_delete)
        .prevent_extensions(|_, _, _| Ok(false.into()))
        .build(context)?
        .into();
    if let Some(data) = target.downcast_ref::<CollectionTarget>() {
        *data.proxy.borrow_mut() = Some(proxy.clone());
    }
    Ok(proxy.into())
}

/// The collection `this` is: the target itself (a prototype accessor
/// reached through the proxy runs on it), or the target the proxy hands
/// out for the private key.
fn collection_this(this: &JsValue, context: &mut Context) -> JsResult<JsObject> {
    let o = this.as_object().ok_or_else(illegal_invocation)?;
    if o.is::<CollectionTarget>() {
        return Ok(o);
    }
    let key = dom(context)?.borrow().collection_key.clone().ok_or_else(illegal_invocation)?;
    let target = o.get(key, context)?;
    target.as_object().filter(|t| t.is::<CollectionTarget>()).ok_or_else(illegal_invocation)
}

/// The kind and the members now of the collection `this` is.
fn collection_parts(this: &JsValue, context: &mut Context) -> JsResult<(CollectionKind, Vec<NodeId>)> {
    let target = collection_this(this, context)?;
    let kind = target.downcast_ref::<CollectionTarget>().map(|d| d.kind.clone()).ok_or_else(illegal_invocation)?;
    let (_, members) = collection_of(&[target.into()], context)?;
    Ok((kind, members))
}

/// The select an `HTMLOptionsCollection` is rooted at, for the members
/// written in script; any other receiver is an illegal invocation.
pub(crate) fn options_owner(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (kind, _) = collection_parts(args.get_or_undefined(0), context)?;
    let CollectionKind::SelectOptions(node) = kind else { return Err(illegal_invocation()) };
    let id = node.resolve(&dom(context)?.borrow().doc).ok_or_else(illegal_invocation)?;
    wrap(id, context)
}

/// What a collection answers to a name: nothing, the element with that
/// `id` or `name`, or, for a form controls collection with several, a
/// `RadioNodeList` of them.
fn collection_named(kind: &CollectionKind, members: &[NodeId], name: &str, context: &mut Context) -> JsResult<Option<JsValue>> {
    if name.is_empty() || kind.is_node_list() {
        return Ok(None);
    }
    let found: Vec<NodeId> = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        members.iter().copied().filter(|&m| dom.doc.element(m).is_some_and(|e| answers_to(e, name))).take(2).collect()
    };
    Ok(match (found.as_slice(), kind) {
        ([], _) => None,
        ([_, _], CollectionKind::FormElements(n)) => Some(collection_proxy(CollectionKind::Radio(n.clone(), RadioSource::Form, name.to_owned()), context)?),
        ([_, _], CollectionKind::Special(n, crate::members::Special::FieldsetElements)) => {
            Some(collection_proxy(CollectionKind::Radio(n.clone(), RadioSource::Fieldset, name.to_owned()), context)?)
        }
        ([first, ..], _) => Some(wrap(*first, context)?),
    })
}

// ----- form and select elements as legacy platform objects -----

/// The form or select behind an element proxy's target: its node and
/// whether it is a form.
fn exotic_element(args: &[JsValue], context: &mut Context) -> JsResult<(JsObject, NodeId, bool)> {
    let target = args.first().and_then(JsValue::as_object).ok_or_else(illegal_invocation)?;
    let id = target.downcast_ref::<DomNode>().and_then(|d| d.id).ok_or_else(illegal_invocation)?;
    let shared = dom(context)?;
    let dom = shared.borrow();
    let form = dom.doc.element(id).is_some_and(|e| &*e.name.local == "form");
    Ok((target, id, form))
}

/// The supported property indices: a form's `elements`, a select's
/// options.
fn exotic_members(id: NodeId, form: bool, context: &mut Context) -> JsResult<Vec<NodeId>> {
    let shared = dom(context)?;
    let dom = shared.borrow();
    Ok(if form { dom.doc.form_elements(id) } else { dom.doc.list_of_options(id) })
}

/// Whether the trap's key is a supported property name of the form
/// (HTML §4.10.3), from the names as of this generation.
fn form_supports(id: NodeId, form: bool, args: &[JsValue], context: &mut Context) -> JsResult<bool> {
    let key = args.get_or_undefined(1);
    if !form || key.is_symbol() {
        return Ok(false);
    }
    let name = key.to_string(context)?.to_std_string_escaped();
    let shared = dom(context)?;
    let mut dom = shared.borrow_mut();
    let generation = dom.generation;
    if dom.form_names.get(&id).is_none_or(|(g, _)| *g != generation) {
        let names = dom.doc.form_supported_names(id).into_iter().collect();
        dom.form_names.insert(id, (generation, names));
    }
    Ok(dom.form_names.get(&id).is_some_and(|(_, names)| names.contains(&name)))
}

/// What the form answers to a name it supports: the element, or a live
/// `RadioNodeList` of its controls (or images) with the name.
fn form_named_value(id: NodeId, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = args.get_or_undefined(1).to_string(context)?.to_std_string_escaped();
    let found = {
        let shared = dom(context)?;
        let mut dom = shared.borrow_mut();
        let found = dom.doc.form_named(id, &name);
        // A name remembered now is a supported name from now on.
        dom.form_names.remove(&id);
        found
    };
    match found {
        browser_dom::forms::FormNamed::None => Ok(JsValue::undefined()),
        browser_dom::forms::FormNamed::One(element) => wrap(element, context),
        browser_dom::forms::FormNamed::Many { images } => {
            let source = if images { RadioSource::FormImages } else { RadioSource::Form };
            collection_proxy(CollectionKind::Radio(DomNode { id: Some(id) }, source, name), context)
        }
    }
}

fn exotic_own(target: &JsObject, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let fns = reflect_fns(context)?;
    fns.descriptor.call(&JsValue::undefined(), &[target.clone().into(), args.get_or_undefined(1).clone()], context)
}

/// A form's name is seen when nothing a script put on the element has
/// it (`[LegacyOverrideBuiltIns]`: the prototypes do not count).
fn form_name_visible(target: &JsObject, id: NodeId, form: bool, args: &[JsValue], context: &mut Context) -> JsResult<bool> {
    Ok(form_supports(id, form, args, context)? && exotic_own(target, args, context)?.is_undefined())
}

fn exotic_get(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, id, form) = exotic_element(args, context)?;
    if let Some(i) = collection_index(args, context)? {
        if let Some(&member) = exotic_members(id, form, context)?.get(i) {
            return wrap(member, context);
        }
    } else if form_name_visible(&target, id, form, args, context)? {
        return form_named_value(id, args, context);
    }
    let fns = reflect_fns(context)?;
    fns.get.call(&JsValue::undefined(), &[target.into(), args.get_or_undefined(1).clone(), args.get_or_undefined(2).clone()], context)
}

fn exotic_has(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, id, form) = exotic_element(args, context)?;
    if let Some(i) = collection_index(args, context)?
        && i < exotic_members(id, form, context)?.len()
    {
        return Ok(true.into());
    }
    let fns = reflect_fns(context)?;
    if fns.has.call(&JsValue::undefined(), &[target.into(), args.get_or_undefined(1).clone()], context)?.to_boolean() {
        return Ok(true.into());
    }
    Ok((collection_index(args, context)?.is_none() && form_supports(id, form, args, context)?).into())
}

fn exotic_descriptor(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, id, form) = exotic_element(args, context)?;
    let (value, writable, enumerable) = if let Some(i) = collection_index(args, context)? {
        match exotic_members(id, form, context)?.get(i) {
            Some(&member) => (wrap(member, context)?, !form, true),
            None => return exotic_own(&target, args, context),
        }
    } else {
        let own = exotic_own(&target, args, context)?;
        if !own.is_undefined() || !form_supports(id, form, args, context)? {
            return Ok(own);
        }
        (form_named_value(id, args, context)?, false, false)
    };
    Ok(ObjectInitializer::new(context)
        .property(js_string!("value"), value, Attribute::all())
        .property(js_string!("writable"), writable, Attribute::all())
        .property(js_string!("enumerable"), enumerable, Attribute::all())
        .property(js_string!("configurable"), true, Attribute::all())
        .build()
        .into())
}

fn exotic_keys(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, id, form) = exotic_element(args, context)?;
    let count = exotic_members(id, form, context)?.len();
    let names = if form { dom(context)?.borrow().doc.form_supported_names(id) } else { Vec::new() };
    let is_index = |n: &str| n.parse::<usize>().is_ok_and(|i| i < count && i.to_string() == n);
    let mut keys: Vec<JsValue> = (0..count).map(|i| js_str(&i.to_string())).collect();
    keys.extend(names.iter().filter(|n| !is_index(n)).map(|n| js_str(n)));
    let fns = reflect_fns(context)?;
    let own = fns.own_keys.call(&JsValue::undefined(), &[target.into()], context)?;
    let own = own.as_object().ok_or_else(illegal_invocation)?;
    let length = own.get(js_string!("length"), context)?.to_length(context)?;
    for i in 0..length {
        let key = own.get(i, context)?;
        if !key.as_string().is_some_and(|text| names.contains(&text.to_std_string_escaped())) {
            keys.push(key);
        }
    }
    Ok(JsArray::from_iter(keys, context).into())
}

/// Assigning to a form or select (WebIDL's `[[Set]]`): an index of a
/// select is its options' setter; the rest is an ordinary assignment in
/// which a supported index is a data property and the names are not
/// seen.
fn exotic_set(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, id, form) = exotic_element(args, context)?;
    let receiver = args.get_or_undefined(3);
    let same = match receiver.as_object() {
        Some(r) => dom(context)?.borrow().wrappers.get(&id).is_some_and(|w| JsObject::equals(w, &r)),
        None => false,
    };
    let index = collection_index(args, context)?;
    if same && !form && let Some(i) = index {
        set_option(id, i, args.get_or_undefined(2), context)?;
        return Ok(true.into());
    }
    let member = match index {
        Some(i) => exotic_members(id, form, context)?.get(i).copied(),
        None => None,
    };
    let stand_in = match member {
        Some(member) => {
            let object = JsObject::with_null_proto();
            object.set_prototype(target.prototype());
            let value = wrap(member, context)?;
            object.define_property_or_throw(
                args.get_or_undefined(1).to_property_key(context)?,
                boa_engine::property::PropertyDescriptor::builder().value(value).writable(!form).enumerable(true).configurable(true),
                context,
            )?;
            object
        }
        None => target,
    };
    let fns = reflect_fns(context)?;
    fns.set.call(
        &JsValue::undefined(),
        &[stand_in.into(), args.get_or_undefined(1).clone(), args.get_or_undefined(2).clone(), receiver.clone()],
        context,
    )
}

fn exotic_define(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, id, form) = exotic_element(args, context)?;
    if let Some(i) = collection_index(args, context)? {
        if form {
            return Ok(false.into());
        }
        let Some(descriptor) = args.get_or_undefined(2).as_object() else { return Ok(false.into()) };
        if !descriptor.has_property(js_string!("value"), context)? && !descriptor.has_property(js_string!("writable"), context)? {
            return Ok(false.into());
        }
        let value = descriptor.get(js_string!("value"), context)?;
        set_option(id, i, &value, context)?;
        return Ok(true.into());
    }
    if form_supports(id, form, args, context)? {
        return Ok(false.into());
    }
    let fns = reflect_fns(context)?;
    fns.define.call(&JsValue::undefined(), &[target.into(), args.get_or_undefined(1).clone(), args.get_or_undefined(2).clone()], context)
}

fn exotic_delete(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, id, form) = exotic_element(args, context)?;
    if let Some(i) = collection_index(args, context)? {
        return Ok((i >= exotic_members(id, form, context)?.len()).into());
    }
    if form_name_visible(&target, id, form, args, context)? {
        return Ok(false.into());
    }
    let fns = reflect_fns(context)?;
    fns.delete.call(&JsValue::undefined(), &[target.into(), args.get_or_undefined(1).clone()], context)
}

/// The proxy scripts see a `form` or `select` element through: its
/// indexed properties (a form's controls, a select's options), a form's
/// named ones, a select's indexed setter.
fn exotic_wrapper(target: JsObject, id: NodeId, context: &mut Context) -> JsResult<JsObject> {
    let proxy: JsObject = JsProxy::builder(target)
        .get(exotic_get)
        .has(exotic_has)
        .own_keys(exotic_keys)
        .get_own_property_descriptor(exotic_descriptor)
        .set(exotic_set)
        .define_property(exotic_define)
        .delete_property(exotic_delete)
        .prevent_extensions(|_, _, _| Ok(false.into()))
        .build(context)?
        .into();
    dom(context)?.borrow_mut().exotic.push((proxy.clone(), id));
    Ok(proxy)
}

/// `HTMLFormControlsCollection.namedItem(name)`.
fn controls_named_item(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (kind, members) = collection_parts(this, context)?;
    if !kind.is_form_controls() {
        return Err(illegal_invocation());
    }
    if args.is_empty() {
        return Err(JsNativeError::typ()
            .with_message("Failed to execute 'namedItem' on 'HTMLFormControlsCollection': 1 argument required, but only 0 present.")
            .into());
    }
    let name = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    Ok(collection_named(&kind, &members, &name, context)?.unwrap_or(JsValue::null()))
}

/// The radio buttons of a `RadioNodeList`, each with its `value`
/// attribute.
fn radio_buttons(this: &JsValue, context: &mut Context) -> JsResult<Vec<(NodeId, Option<String>)>> {
    let (kind, members) = collection_parts(this, context)?;
    if !matches!(kind, CollectionKind::Radio(..)) {
        return Err(illegal_invocation());
    }
    let shared = dom(context)?;
    let dom = shared.borrow();
    Ok(members
        .into_iter()
        .filter(|&m| dom.doc.input_type(m) == Some(browser_dom::forms::InputType::Radio))
        .map(|m| (m, dom.doc.element(m).and_then(|e| e.attr("value")).map(str::to_owned)))
        .collect())
}

/// `RadioNodeList.value`: the value of the first checked radio button,
/// "on" when it has no `value` attribute; empty when none is checked.
fn radio_value_get(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let buttons = radio_buttons(this, context)?;
    let shared = dom(context)?;
    let dom = shared.borrow();
    Ok(match buttons.into_iter().find(|(m, _)| dom.doc.checkedness(*m)) {
        Some((_, value)) => js_str(value.as_deref().unwrap_or("on")),
        None => js_str(""),
    })
}

/// The setter: the first radio button whose `value` attribute is the new
/// value (or, for "on", is absent) is checked.
fn radio_value_set(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let buttons = radio_buttons(this, context)?;
    let wanted = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    let found = buttons.into_iter().find(|(_, value)| match value {
        Some(v) => *v == wanted,
        None => wanted == "on",
    });
    if let Some((button, _)) = found {
        let shared = dom(context)?;
        let mut dom = shared.borrow_mut();
        dom.doc.set_checkedness(button, true, true);
        dom.note_controls_changed();
    }
    Ok(JsValue::undefined())
}

/// `HTMLFormControlsCollection`, `HTMLOptionsCollection` (its members
/// are `members.rs`'s) and `RadioNodeList`, under `HTMLCollection` and
/// `NodeList`; and the private key of the collection proxies.
pub(crate) fn register_form_collections(context: &mut Context) -> JsResult<()> {
    let key = boa_engine::JsSymbol::new(Some(js_string!("collection target")))
        .ok_or_else(|| JsNativeError::error().with_message("no symbol"))?;
    dom(context)?.borrow_mut().collection_key = Some(key);
    let pair = |context: &mut Context, node_list: bool| -> JsResult<(JsObject, JsObject)> {
        let class = if node_list { context.get_global_class::<NodeListClass>() } else { context.get_global_class::<HtmlCollectionClass>() };
        let class = class.ok_or_else(|| JsNativeError::typ().with_message("class not registered"))?;
        Ok((class.prototype(), class.constructor()))
    };
    let html = pair(context, false)?;
    let controls = crate::window::interface("HTMLFormControlsCollection", Some(html.clone()), context)?;
    let options = crate::window::interface("HTMLOptionsCollection", Some(html), context)?;
    let nodes = pair(context, true)?;
    let radio = crate::window::interface("RadioNodeList", Some(nodes), context)?;
    let named = boa_engine::object::FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(controls_named_item))
        .name(js_string!("namedItem"))
        .length(1)
        .build();
    controls.define_property_or_throw(
        js_string!("namedItem"),
        boa_engine::property::PropertyDescriptor::builder().value(named).writable(true).enumerable(true).configurable(true),
        context,
    )?;
    let get = getter(context, "value", NativeFunction::from_fn_ptr(radio_value_get));
    let set = setter(context, "value", NativeFunction::from_fn_ptr(radio_value_set));
    radio.define_property_or_throw(
        js_string!("value"),
        boa_engine::property::PropertyDescriptor::builder().get(get).set(set).enumerable(true).configurable(true),
        context,
    )?;
    dom(context)?.borrow_mut().collection_protos = Some([controls, options, radio]);
    Ok(())
}

/// The members of the collection behind a trap's target, from the cache
/// when the arena has not changed.
fn collection_of(args: &[JsValue], context: &mut Context) -> JsResult<(JsObject, Vec<NodeId>)> {
    let target = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(illegal_invocation)?;
    let members = {
        let data = target.downcast_ref::<CollectionTarget>().ok_or_else(illegal_invocation)?;
        let shared = dom(context)?;
        let dom = shared.borrow();
        let mut cache = data.cache.borrow_mut();
        match &*cache {
            Some((generation, members)) if *generation == dom.generation => members.clone(),
            _ => {
                let members = collection_members(&dom, &data.kind);
                *cache = Some((dom.generation, members.clone()));
                members
            }
        }
    };
    Ok((target.clone(), members))
}

/// The trap's key as an index, if it is a canonical array index.
fn collection_index(args: &[JsValue], context: &mut Context) -> JsResult<Option<usize>> {
    let key = args.get_or_undefined(1);
    if key.is_symbol() {
        return Ok(None);
    }
    let text = key.to_string(context)?.to_std_string_escaped();
    if text == "0" || (!text.starts_with('0') && text.bytes().all(|b| b.is_ascii_digit()) && !text.is_empty()) {
        Ok(text.parse().ok())
    } else {
        Ok(None)
    }
}

fn collection_get(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, members) = collection_of(args, context)?;
    // The private key: the target itself, for a member called on the
    // proxy (`collection_this`).
    if let Some(symbol) = args.get_or_undefined(1).as_symbol()
        && dom(context)?.borrow().collection_key.as_ref() == Some(&symbol)
    {
        return Ok(target.into());
    }
    if let Some(i) = collection_index(args, context)? {
        return match members.get(i) {
            Some(&id) => wrap(id, context),
            None => Ok(JsValue::undefined()),
        };
    }
    let key = args.get_or_undefined(1);
    let name = (!key.is_symbol()).then(|| key.to_string(context).map(|s| s.to_std_string_escaped())).transpose()?;
    let key = key.to_property_key(context)?;
    // An `HTMLCollection`'s named properties (DOM §4.2.10.2): a member
    // whose `id`, or (an HTML element's) `name`, is the key, after the
    // interface's own properties.
    let kind = target.downcast_ref::<CollectionTarget>().map(|d| d.kind.clone());
    if let Some(kind) = kind.filter(|k| !k.is_node_list())
        && let Some(name) = name.filter(|n| !n.is_empty())
        && !target.has_property(key.clone(), context)?
        && let Some(found) = collection_named(&kind, &members, &name, context)?
    {
        return Ok(found);
    }
    target.get(key, context)
}

/// The select of an options collection behind a trap's target.
fn options_select(target: &JsObject, context: &mut Context) -> JsResult<Option<NodeId>> {
    let node = match target.downcast_ref::<CollectionTarget>().map(|d| d.kind.clone()) {
        Some(CollectionKind::SelectOptions(node)) => node,
        _ => return Ok(None),
    };
    Ok(node.resolve(&dom(context)?.borrow().doc))
}

/// `HTMLOptionsCollection`'s indexed setter.
fn set_option(select: NodeId, index: usize, value: &JsValue, context: &mut Context) -> JsResult<()> {
    let Some(setter) = dom(context)?.borrow().option_setter.clone() else { return Ok(()) };
    let select = wrap(select, context)?;
    setter.call(&JsValue::undefined(), &[select, (index as f64).into(), value.clone()], context)?;
    Ok(())
}

/// The supported property names of an `HTMLCollection` (DOM §4.2.10.2):
/// each member's `id`, then its `name` when it is an HTML element, once
/// each, in tree order. A `NodeList` has none.
fn collection_names(target: &JsObject, members: &[NodeId], context: &mut Context) -> JsResult<Vec<String>> {
    let node_list = target.downcast_ref::<CollectionTarget>().is_none_or(|d| d.kind.is_node_list());
    if node_list {
        return Ok(Vec::new());
    }
    let shared = dom(context)?;
    let dom = shared.borrow();
    let mut seen = std::collections::HashSet::new();
    let mut names = Vec::new();
    for &m in members {
        let Some(e) = dom.doc.element(m) else { continue };
        for name in [e.id(), e.is_html().then(|| e.attr("name")).flatten()].into_iter().flatten() {
            if !name.is_empty() && seen.insert(name) {
                names.push(name.to_owned());
            }
        }
    }
    Ok(names)
}

/// Whether the trap's key is a supported property name.
fn collection_supports(target: &JsObject, members: &[NodeId], args: &[JsValue], context: &mut Context) -> JsResult<bool> {
    let key = args.get_or_undefined(1);
    if key.is_symbol() || target.downcast_ref::<CollectionTarget>().is_none_or(|d| d.kind.is_node_list()) {
        return Ok(false);
    }
    let name = key.to_string(context)?.to_std_string_escaped();
    if name.is_empty() {
        return Ok(false);
    }
    let shared = dom(context)?;
    let dom = shared.borrow();
    Ok(members.iter().any(|&m| dom.doc.element(m).is_some_and(|e| answers_to(e, &name))))
}

/// The descriptor of the property the object behind the proxy has
/// itself under the trap's key (something a script put on it).
fn collection_own(target: &JsObject, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let fns = reflect_fns(context)?;
    fns.descriptor.call(&JsValue::undefined(), &[target.clone().into(), args.get_or_undefined(1).clone()], context)
}

/// The named property visibility algorithm (WebIDL §3.9.8): a supported
/// name nothing of the object or its prototypes has.
fn collection_named_visible(target: &JsObject, members: &[NodeId], args: &[JsValue], context: &mut Context) -> JsResult<bool> {
    if !collection_supports(target, members, args, context)? {
        return Ok(false);
    }
    let key = args.get_or_undefined(1).to_property_key(context)?;
    Ok(!target.has_property(key, context)?)
}

/// Assigning to a collection (WebIDL's legacy platform object `[[Set]]`):
/// an index of an options collection is its setter; anything else is an
/// ordinary assignment in which an index the collection has is a data
/// property (read-only but for an options collection) and the names are
/// not seen.
fn collection_set(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, members) = collection_of(args, context)?;
    let receiver = args.get_or_undefined(3);
    let proxy = target.downcast_ref::<CollectionTarget>().and_then(|d| d.proxy.borrow().clone());
    let same = match (receiver.as_object(), proxy) {
        (Some(r), Some(p)) => JsObject::equals(&r, &p),
        _ => false,
    };
    let index = collection_index(args, context)?;
    let select = options_select(&target, context)?;
    if same && let (Some(i), Some(select)) = (index, select) {
        set_option(select, i, args.get_or_undefined(2), context)?;
        return Ok(true.into());
    }
    let stand_in = match index.and_then(|i| members.get(i).copied()) {
        Some(member) => {
            let object = JsObject::with_null_proto();
            object.set_prototype(target.prototype());
            let value = wrap(member, context)?;
            object.define_property_or_throw(
                args.get_or_undefined(1).to_property_key(context)?,
                boa_engine::property::PropertyDescriptor::builder().value(value).writable(select.is_some()).enumerable(true).configurable(true),
                context,
            )?;
            object
        }
        None => target.clone(),
    };
    let fns = reflect_fns(context)?;
    fns.set.call(
        &JsValue::undefined(),
        &[stand_in.into(), args.get_or_undefined(1).clone(), args.get_or_undefined(2).clone(), receiver.clone()],
        context,
    )
}

/// Defining on a collection: an index is the indexed setter with a data
/// descriptor's value, and fails where there is no setter; a supported
/// name cannot be defined over.
fn collection_define(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, members) = collection_of(args, context)?;
    if let Some(i) = collection_index(args, context)? {
        let Some(select) = options_select(&target, context)? else { return Ok(false.into()) };
        let Some(descriptor) = args.get_or_undefined(2).as_object() else { return Ok(false.into()) };
        if !descriptor.has_property(js_string!("value"), context)? && !descriptor.has_property(js_string!("writable"), context)? {
            return Ok(false.into());
        }
        let value = descriptor.get(js_string!("value"), context)?;
        set_option(select, i, &value, context)?;
        return Ok(true.into());
    }
    if collection_supports(&target, &members, args, context)? && collection_own(&target, args, context)?.is_undefined() {
        return Ok(false.into());
    }
    let fns = reflect_fns(context)?;
    fns.define.call(&JsValue::undefined(), &[target.into(), args.get_or_undefined(1).clone(), args.get_or_undefined(2).clone()], context)
}

/// Deleting from a collection: an index it has and a visible name stay.
fn collection_delete(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, members) = collection_of(args, context)?;
    if let Some(i) = collection_index(args, context)? {
        return Ok((i >= members.len()).into());
    }
    if collection_own(&target, args, context)?.is_undefined() && collection_named_visible(&target, &members, args, context)? {
        return Ok(false.into());
    }
    let fns = reflect_fns(context)?;
    fns.delete.call(&JsValue::undefined(), &[target.into(), args.get_or_undefined(1).clone()], context)
}

fn collection_has(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, members) = collection_of(args, context)?;
    if let Some(i) = collection_index(args, context)? {
        return Ok((i < members.len()).into());
    }
    let key = args.get_or_undefined(1).to_property_key(context)?;
    if target.has_property(key, context)? {
        return Ok(true.into());
    }
    Ok(collection_supports(&target, &members, args, context)?.into())
}

/// The own keys: the indices, the supported names, then what a script
/// put on the object.
fn collection_keys(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, members) = collection_of(args, context)?;
    let names = collection_names(&target, &members, context)?;
    let mut keys: Vec<JsValue> = (0..members.len()).map(|i| js_str(&i.to_string())).collect();
    // A name that reads as an index the collection has is that index.
    let is_index = |n: &str| n.parse::<usize>().is_ok_and(|i| i < members.len() && i.to_string() == n);
    keys.extend(names.iter().filter(|n| !is_index(n)).map(|n| js_str(n)));
    let fns = reflect_fns(context)?;
    let own = fns.own_keys.call(&JsValue::undefined(), &[target.into()], context)?;
    let own = own.as_object().ok_or_else(illegal_invocation)?;
    let count = own.get(js_string!("length"), context)?.to_length(context)?;
    for i in 0..count {
        let key = own.get(i, context)?;
        let listed = match key.as_string() {
            Some(text) => names.contains(&text.to_std_string_escaped()),
            None => false,
        };
        if !listed {
            keys.push(key);
        }
    }
    Ok(JsArray::from_iter(keys, context).into())
}

fn collection_descriptor(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, members) = collection_of(args, context)?;
    let (value, writable, enumerable) = if let Some(i) = collection_index(args, context)? {
        match members.get(i) {
            // An options collection's indices can be assigned.
            Some(&id) => (wrap(id, context)?, options_select(&target, context)?.is_some(), true),
            None => return Ok(JsValue::undefined()),
        }
    } else {
        let own = collection_own(&target, args, context)?;
        if !own.is_undefined() || !collection_named_visible(&target, &members, args, context)? {
            return Ok(own);
        }
        let kind = target.downcast_ref::<CollectionTarget>().map(|d| d.kind.clone()).ok_or_else(illegal_invocation)?;
        let name = args.get_or_undefined(1).to_string(context)?.to_std_string_escaped();
        match collection_named(&kind, &members, &name, context)? {
            Some(value) => (value, false, false),
            None => return Ok(JsValue::undefined()),
        }
    };
    Ok(ObjectInitializer::new(context)
        .property(js_string!("value"), value, Attribute::all())
        .property(js_string!("writable"), writable, Attribute::all())
        .property(js_string!("enumerable"), enumerable, Attribute::all())
        .property(js_string!("configurable"), true, Attribute::all())
        .build()
        .into())
}

// ----- dataset (DOMStringMap) -----

/// The target behind a `dataset` proxy: which element it reads.
#[derive(Debug, Clone, Trace, Finalize, JsData)]
struct DatasetTarget {
    #[unsafe_ignore_trace]
    id: NodeId,
}

/// `dataset.fooBar` is the `data-foo-bar` attribute: a `Proxy` whose
/// traps read and write the element's attributes, so it is always live.
fn dataset_proxy(id: NodeId, context: &mut Context) -> JsResult<JsValue> {
    let target = JsObject::from_proto_and_data(
        context.intrinsics().constructors().object().prototype(),
        DatasetTarget { id },
    );
    let proxy = JsProxy::builder(target)
        .get(dataset_get)
        .set(dataset_set)
        .has(dataset_has)
        .delete_property(dataset_delete)
        .own_keys(dataset_keys)
        .get_own_property_descriptor(dataset_descriptor)
        .build(context)?;
    Ok(proxy.into())
}

/// The element a trap's target argument stands for.
fn dataset_target(args: &[JsValue]) -> JsResult<(JsObject, NodeId)> {
    let target = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(illegal_invocation)?;
    let id = target
        .downcast_ref::<DatasetTarget>()
        .map(|t| t.id)
        .ok_or_else(illegal_invocation)?;
    Ok((target.clone(), id))
}

/// The trap's key as a string; `None` for a symbol.
fn dataset_key(args: &[JsValue], context: &mut Context) -> JsResult<Option<String>> {
    let key = args.get_or_undefined(1);
    if key.is_symbol() {
        return Ok(None);
    }
    Ok(Some(key.to_string(context)?.to_std_string_escaped()))
}

/// `fooBar` → `data-foo-bar`. `None` when the name cannot be an
/// attribute (a `-` followed by a lower-case letter, per the DOM).
fn dataset_attr_name(prop: &str) -> Option<String> {
    let bytes = prop.as_bytes();
    if bytes.windows(2).any(|w| w[0] == b'-' && w[1].is_ascii_lowercase()) {
        return None;
    }
    let mut name = String::with_capacity(prop.len() + 5);
    name.push_str("data-");
    for c in prop.chars() {
        if c.is_ascii_uppercase() {
            name.push('-');
            name.push(c.to_ascii_lowercase());
        } else {
            name.push(c);
        }
    }
    Some(name)
}

/// `data-foo-bar` → `fooBar`. `None` for an attribute the map skips
/// (not `data-`, or with an upper-case ASCII letter).
fn dataset_prop_name(attr: &str) -> Option<String> {
    let rest = attr.strip_prefix("data-")?;
    if rest.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let mut out = String::with_capacity(rest.len());
    let mut upper_next = false;
    for c in rest.chars() {
        if c == '-' && !upper_next {
            upper_next = true;
        } else if upper_next {
            upper_next = false;
            if c.is_ascii_lowercase() {
                out.push(c.to_ascii_uppercase());
            } else {
                out.push('-');
                out.push(c);
            }
        } else {
            out.push(c);
        }
    }
    if upper_next {
        out.push('-');
    }
    Some(out)
}

fn dataset_read(id: NodeId, attr: &str, context: &mut Context) -> JsResult<Option<String>> {
    let shared = dom(context)?;
    let dom = shared.borrow();
    Ok(dom
        .doc
        .contains(id)
        .then(|| dom.doc.get(id).as_element().and_then(|e| e.attr(attr).map(str::to_owned)))
        .flatten())
}

fn dataset_get(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, id) = dataset_target(args)?;
    if let Some(key) = dataset_key(args, context)?
        && let Some(attr) = dataset_attr_name(&key)
        && let Some(value) = dataset_read(id, &attr, context)?
    {
        return Ok(js_str(&value));
    }
    // Anything else (`toString`, symbols) comes from the plain target.
    let key = args.get_or_undefined(1).to_property_key(context)?;
    target.get(key, context)
}

fn dataset_set(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (_, id) = dataset_target(args)?;
    let Some(key) = dataset_key(args, context)? else {
        return Ok(false.into());
    };
    let value = args.get_or_undefined(2).to_string(context)?.to_std_string_escaped();
    let Some(attr) = dataset_attr_name(&key) else {
        return Err(dom_exception("SyntaxError", &format!("'{key}' is not a valid dataset property name"), context));
    };
    if !valid_attribute_name(&attr) {
        return Err(dom_exception("InvalidCharacterError", &format!("'{attr}' is not a valid attribute name"), context));
    }
    let shared = dom(context)?;
    let mut dom = shared.borrow_mut();
    dom.generation += 1;
    if dom.doc.contains(id) {
        let connected = dom.doc.is_connected(id);
        if let Some(e) = dom.doc.get_mut(id).as_element_mut() {
            let old = e.attr(&attr).map(str::to_owned);
            e.set_attr(&attr, &value);
            dom.record_attr(id, &attr, None, old.clone());
            if connected {
                dom.note_attr(id, &attr, old);
            }
        }
    }
    drop(dom);
    crate::observers::drain(context);
    crate::custom::settle(context);
    Ok(true.into())
}

fn dataset_has(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (_, id) = dataset_target(args)?;
    let Some(key) = dataset_key(args, context)? else {
        return Ok(false.into());
    };
    let Some(attr) = dataset_attr_name(&key) else {
        return Ok(false.into());
    };
    Ok(dataset_read(id, &attr, context)?.is_some().into())
}

fn dataset_delete(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (_, id) = dataset_target(args)?;
    let Some(key) = dataset_key(args, context)? else {
        return Ok(true.into());
    };
    let Some(attr) = dataset_attr_name(&key) else {
        return Ok(true.into());
    };
    let shared = dom(context)?;
    let mut dom = shared.borrow_mut();
    dom.generation += 1;
    if dom.doc.contains(id) {
        let connected = dom.doc.is_connected(id);
        if let Some(e) = dom.doc.get_mut(id).as_element_mut()
            && e.attr(&attr).is_some()
        {
            let old = e.attr(&attr).map(str::to_owned);
            e.remove_attr(&attr);
            dom.record_attr(id, &attr, None, old.clone());
            if connected {
                dom.note_attr(id, &attr, old);
            }
        }
    }
    drop(dom);
    crate::observers::drain(context);
    crate::custom::settle(context);
    Ok(true.into())
}

fn dataset_keys(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (_, id) = dataset_target(args)?;
    let names: Vec<JsValue> = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        dom.doc
            .contains(id)
            .then(|| dom.doc.get(id).as_element())
            .flatten()
            .map(|e| {
                e.attrs
                    .iter()
                    .filter_map(|a| dataset_prop_name(&a.name.local))
                    .map(|n| js_str(&n))
                    .collect()
            })
            .unwrap_or_default()
    };
    Ok(JsArray::from_iter(names, context).into())
}

fn dataset_descriptor(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (_, id) = dataset_target(args)?;
    let value = match dataset_key(args, context)?.and_then(|k| dataset_attr_name(&k)) {
        Some(attr) => dataset_read(id, &attr, context)?,
        None => None,
    };
    let Some(value) = value else {
        return Ok(JsValue::undefined());
    };
    Ok(ObjectInitializer::new(context)
        .property(js_string!("value"), js_str(&value), Attribute::all())
        .property(js_string!("writable"), true, Attribute::all())
        .property(js_string!("enumerable"), true, Attribute::all())
        .property(js_string!("configurable"), true, Attribute::all())
        .build()
        .into())
}

// ----- DOMTokenList (classList) -----

/// A live view of an element's attribute (`class`, `rel`, `sandbox`,
/// ...) as a token set, with the tokens the attribute supports when it
/// defines them.
#[derive(Debug, Clone, Trace, Finalize, JsData)]
struct TokenList {
    #[unsafe_ignore_trace]
    id: NodeId,
    #[unsafe_ignore_trace]
    attr: &'static str,
    #[unsafe_ignore_trace]
    supported: Option<&'static [&'static str]>,
}

/// The `DOMTokenList` over `attr` of `id` (`[SameObject]`).
pub(crate) fn token_list_for(id: NodeId, attr: &'static str, supported: Option<&'static [&'static str]>, context: &mut Context) -> JsResult<JsValue> {
    let shared = dom(context)?;
    if let Some(o) = shared.borrow().attr_token_lists.get(&(id, attr)) {
        return Ok(o.clone().into());
    }
    let proto = prototype_of::<TokenListClass>(context)?;
    let list = JsObject::from_proto_and_data(proto, TokenList { id, attr, supported });
    shared.borrow_mut().attr_token_lists.insert((id, attr), list.clone());
    Ok(list.into())
}

#[derive(Clone, Trace, Finalize)]
enum TokenProp {
    Length,
    Value,
}

#[derive(Clone, Trace, Finalize)]
enum TokenMethod {
    Item,
    Contains,
    ToString,
    Add,
    Remove,
    Toggle,
    Replace,
    Supports,
    Values,
    Keys,
    Entries,
    ForEach,
}

fn token_attr(doc: &Document, id: NodeId, attr: &str) -> Option<String> {
    doc.contains(id).then(|| doc.get(id).as_element().and_then(|e| e.attr_ns("", attr).map(str::to_owned))).flatten()
}

/// `value = `: the attribute as given.
fn token_set_value(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let list = this_token_list(this)?;
    let value = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    crate::custom::with_reactions(context, |context| {
        let shared = dom(context)?;
        write_attribute(&mut shared.borrow_mut(), list.id, "", None, list.attr, Some(&value));
        flush_images(context);
        crate::observers::drain(context);
        Ok(JsValue::undefined())
    })
}

fn this_token_list(this: &JsValue) -> JsResult<TokenList> {
    this.as_object()
        .and_then(|o| o.downcast_ref::<TokenList>().map(|d| d.clone()))
        .ok_or_else(illegal_invocation)
}

/// The attribute's tokens in order, without duplicates (an ordered set).
fn tokens(doc: &Document, id: NodeId, attr: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(value) = token_attr(doc, id, attr) {
        for c in value.split_ascii_whitespace() {
            if !out.iter().any(|t| t == c) {
                out.push(c.to_owned());
            }
        }
    }
    out
}

fn token_get(this: &JsValue, _: &[JsValue], prop: &TokenProp, context: &mut Context) -> JsResult<JsValue> {
    let list = this_token_list(this)?;
    let shared = dom(context)?;
    let dom = shared.borrow();
    Ok(match prop {
        TokenProp::Length => (tokens(&dom.doc, list.id, list.attr).len() as i32).into(),
        TokenProp::Value => js_str(token_attr(&dom.doc, list.id, list.attr).as_deref().unwrap_or("")),
    })
}

/// A token for `add`, `remove` and friends: not empty, no whitespace.
fn check_token(token: &str) -> Result<(), Fail> {
    if token.is_empty() {
        Err(Fail::Dom("SyntaxError", "the token provided must not be empty".to_owned()))
    } else if token.chars().any(|c| c.is_ascii_whitespace()) {
        Err(Fail::Dom("InvalidCharacterError", format!("the token '{token}' contains whitespace")))
    } else {
        Ok(())
    }
}

fn token_call(this: &JsValue, args: &[JsValue], method: &TokenMethod, context: &mut Context) -> JsResult<JsValue> {
    use TokenMethod::*;
    let list = this_token_list(this)?;
    match method {
        // The iteration members work on the tokens as they are now.
        Values | Keys | Entries | ForEach => {
            let found = tokens(&dom(context)?.borrow().doc, list.id, list.attr);
            if matches!(method, ForEach) {
                let Some(callback) = args.get_or_undefined(0).as_object().filter(JsObject::is_callable) else {
                    return Err(JsNativeError::typ().with_message("Failed to execute 'forEach' on 'DOMTokenList': parameter 1 is not of type 'Function'.").into());
                };
                let this_arg = args.get_or_undefined(1).clone();
                // Live: a callback that changes the list changes the walk.
                let mut index = 0;
                loop {
                    let now = tokens(&dom(context)?.borrow().doc, list.id, list.attr);
                    let Some(token) = now.get(index) else { break };
                    callback.call(&this_arg, &[js_str(token), JsValue::from(index as i32), this.clone()], context)?;
                    index += 1;
                }
                return Ok(JsValue::undefined());
            }
            let array = JsArray::from_iter(found.iter().map(|t| js_str(t)), context);
            let name = match method {
                Keys => js_string!("keys"),
                Entries => js_string!("entries"),
                _ => js_string!("values"),
            };
            let iterate = context.intrinsics().constructors().array().prototype().get(name, context)?;
            return match iterate.as_object() {
                Some(f) => f.call(&array.into(), &[], context),
                None => Ok(JsValue::undefined()),
            };
        }
        Supports => {
            let Some(supported) = list.supported else {
                return Err(JsNativeError::typ()
                    .with_message(format!("Failed to execute 'supports' on 'DOMTokenList': DOMTokenList has no supported tokens for '{}'.", list.attr))
                    .into());
            };
            if args.is_empty() {
                return Err(JsNativeError::typ().with_message("Failed to execute 'supports' on 'DOMTokenList': 1 argument required, but only 0 present.").into());
            }
            let token = args[0].to_string(context)?.to_std_string_escaped().to_ascii_lowercase();
            return Ok(supported.contains(&token.as_str()).into());
        }
        _ => {}
    }
    let index = match method {
        Item => Some(args.get_or_undefined(0).to_number(context)?),
        _ => None,
    };
    // String arguments are converted before the borrow: that can run script.
    let count = match method {
        Contains | Toggle => 1,
        Replace => 2,
        Add | Remove => args.len(),
        _ => 0,
    };
    let mut strings = Vec::with_capacity(count);
    for i in 0..count {
        strings.push(args.get_or_undefined(i).to_string(context)?.to_std_string_escaped());
    }
    let force = match method {
        Toggle => args.get(1).filter(|v| !v.is_undefined()).map(JsValue::to_boolean),
        _ => None,
    };
    let shared = dom(context)?;
    let result = {
        let mut dom = shared.borrow_mut();
        token_mutate(&mut dom, list.id, list.attr, method, index, &strings, force)
    };
    flush_images(context);
    crate::observers::drain(context);
    crate::custom::settle(context);
    result.map_err(|fail| fail.into_error(context))
}

fn token_mutate(
    dom: &mut Dom,
    id: NodeId,
    attr: &'static str,
    method: &TokenMethod,
    index: Option<f64>,
    strings: &[String],
    force: Option<bool>,
) -> Result<JsValue, Fail> {
    use TokenMethod::*;
    let mut tokens = tokens(&dom.doc, id, attr);
    let class_attr = |dom: &Dom| token_attr(&dom.doc, id, attr);
    let result = match method {
        Item => {
            let index = index.unwrap_or(f64::NAN);
            if index >= 0.0 && index < tokens.len() as f64 {
                js_str(&tokens[index as usize])
            } else {
                JsValue::null()
            }
        }
        Contains => tokens.iter().any(|t| t == &strings[0]).into(),
        ToString => js_str(class_attr(dom).as_deref().unwrap_or("")),
        Add => {
            for t in strings {
                check_token(t)?;
            }
            for t in strings {
                if !tokens.contains(t) {
                    tokens.push(t.clone());
                }
            }
            JsValue::undefined()
        }
        Remove => {
            for t in strings {
                check_token(t)?;
            }
            tokens.retain(|t| !strings.contains(t));
            JsValue::undefined()
        }
        Toggle => {
            let token = &strings[0];
            check_token(token)?;
            let present = tokens.contains(token);
            match (present, force) {
                (true, Some(true)) => true.into(),
                (false, Some(false)) => false.into(),
                (true, _) => {
                    tokens.retain(|t| t != token);
                    false.into()
                }
                (false, _) => {
                    tokens.push(token.clone());
                    true.into()
                }
            }
        }
        Replace => {
            check_token(&strings[0])?;
            check_token(&strings[1])?;
            match tokens.iter().position(|t| t == &strings[0]) {
                Some(at) => {
                    tokens[at] = strings[1].clone();
                    // The replacement may already be in the set: keep one.
                    let mut seen = Vec::new();
                    tokens.retain(|t| {
                        let new = !seen.contains(t);
                        seen.push(t.clone());
                        new
                    });
                    true.into()
                }
                None => false.into(),
            }
        }
        Supports | Values | Keys | Entries | ForEach => JsValue::undefined(),
    };
    if matches!(method, Add | Remove | Toggle | Replace) {
        // The update steps: an empty set with no attribute stays absent.
        let serialized = tokens.join(" ");
        let had_attr = class_attr(dom).is_some();
        if (had_attr || !tokens.is_empty()) && class_attr(dom).as_deref() != Some(&serialized) && dom.doc.contains(id) {
            write_attribute(dom, id, "", None, attr, Some(&serialized));
        }
    }
    Ok(result)
}
