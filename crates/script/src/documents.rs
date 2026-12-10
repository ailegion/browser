//! Documents other than the page's (DOM §4.5, HTML §8.5):
//! `document.implementation` (`DOMImplementation`), `Document.importNode`
//! and `adoptNode`, `Document.doctype`, `DOMParser` and `XMLDocument`.
//!
//! Such a document is a document node in the page's arena
//! (`browser_dom::documents`): it has no browsing context, so nothing in
//! it is styled, fetched or run, and its wrapper answers the members that
//! read the page's state (`URL`, `readyState`, `title`, ...) from its own.

use boa_engine::{
    Context, JsArgs, JsData, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, js_string,
    object::FunctionObjectBuilder,
    property::PropertyDescriptor,
};
use boa_gc::{Finalize, Trace};
use browser_dom::{NodeId, NodeKind, QuirksMode, documents::OtherDocument};

use crate::dom::{DomNode, dom, dom_exception, illegal_invocation, node_of, wrap};
use crate::{DOC_CHARSET, DOC_COMPAT_MODE, DOC_DOMAIN, DOC_READY_STATE, DOC_REFERRER, DOC_TITLE, DOC_URL, getter, js_str};

/// A `DOMImplementation`: the document it belongs to (`None` the page's).
#[derive(Debug, Clone, Trace, Finalize, JsData)]
struct Implementation {
    #[unsafe_ignore_trace]
    doc: Option<NodeId>,
}

/// A `DOMParser`.
#[derive(Debug, Clone, Trace, Finalize, JsData)]
struct Parser;

fn global_prototype(name: &str, context: &mut Context) -> JsResult<JsObject> {
    let constructor = context.global_object().get(JsString::from(name), context)?;
    constructor
        .as_object()
        .and_then(|c| c.get(js_string!("prototype"), context).ok())
        .and_then(|p| p.as_object())
        .ok_or_else(|| JsNativeError::typ().with_message(format!("{name} is not registered")).into())
}

fn global_pair(name: &str, context: &mut Context) -> JsResult<(JsObject, JsObject)> {
    let constructor = context.global_object().get(JsString::from(name), context)?.as_object();
    let proto = global_prototype(name, context)?;
    match constructor {
        Some(c) => Ok((proto, c)),
        None => Err(JsNativeError::typ().with_message(format!("{name} is not registered")).into()),
    }
}

fn data(object: &JsObject, name: &str, value: JsValue, context: &mut Context) -> JsResult<()> {
    object.define_property_or_throw(
        JsString::from(name),
        PropertyDescriptor::builder().value(value).writable(false).enumerable(true).configurable(true),
        context,
    )?;
    Ok(())
}

/// The wrapper of the document node `id` (not the page's): an
/// `HTMLDocument` or an `XMLDocument`. `location` and `defaultView` are
/// null and `contentType` is its own (own properties over the
/// prototype's, which are the page's).
pub(crate) fn document_wrapper(id: NodeId, html: bool, content_type: &str, context: &mut Context) -> JsResult<JsObject> {
    let proto = global_prototype(if html { "HTMLDocument" } else { "XMLDocument" }, context)?;
    let object = JsObject::from_proto_and_data(proto, DomNode { id: Some(id) });
    data(&object, "location", JsValue::null(), context)?;
    data(&object, "defaultView", JsValue::null(), context)?;
    data(&object, "contentType", js_str(content_type), context)?;
    Ok(object)
}

/// The document `this` is: `None` for the page's, the node of another.
/// Not a document: "Illegal invocation".
fn this_document(this: &JsValue, context: &mut Context) -> JsResult<Option<NodeId>> {
    let node = this.as_object().and_then(|o| node_of(&o, context)).ok_or_else(illegal_invocation)?;
    let Some(id) = node.id else { return Ok(None) };
    let shared = dom(context)?;
    let dom = shared.borrow();
    if !dom.doc.contains(id) || !matches!(dom.doc.get(id).kind, NodeKind::Document) {
        return Err(illegal_invocation());
    }
    Ok((id != dom.doc.root()).then_some(id))
}

/// The document node `this` is, the page's root included.
fn this_document_node(this: &JsValue, context: &mut Context) -> JsResult<NodeId> {
    let other = this_document(this, context)?;
    Ok(match other {
        Some(id) => id,
        None => dom(context)?.borrow().doc.root(),
    })
}

/// The title of the document node `doc` (HTML §3.1.5): the first `title`
/// element's text, white space stripped and collapsed.
fn title_of(doc: &browser_dom::Document, node: NodeId) -> String {
    let title = doc.descendants(node).find(|&n| doc.element(n).is_some_and(|e| e.is_html() && &**e.local_name() == "title"));
    title.map_or_else(String::new, |t| doc.text_content(t).split_ascii_whitespace().collect::<Vec<_>>().join(" "))
}

/// What a `Document.prototype` getter that reads the page's state answers
/// for another document; `None` when `this` is the page's document (or
/// not a document at all: the caller answers as before).
pub(crate) fn other_document_get(this: &JsValue, part: u8, context: &mut Context) -> JsResult<Option<JsValue>> {
    let Some(object) = this.as_object() else { return Ok(None) };
    let Some(DomNode { id: Some(id) }) = node_of(&object, context) else { return Ok(None) };
    let shared = dom(context)?;
    let dom = shared.borrow();
    let Some(meta) = dom.doc.contains(id).then(|| dom.doc.other_document(id)).flatten() else { return Ok(None) };
    Ok(Some(match part {
        DOC_URL => js_str(meta.url.as_ref().map_or("about:blank", |u| u.as_str())),
        DOC_READY_STATE => js_str("complete"),
        DOC_CHARSET => js_str("UTF-8"),
        DOC_COMPAT_MODE => js_str(if meta.quirks_mode == QuirksMode::Quirks { "BackCompat" } else { "CSS1Compat" }),
        DOC_DOMAIN | DOC_REFERRER => js_str(""),
        DOC_TITLE => js_str(&title_of(&dom.doc, id)),
        _ => js_str(""),
    }))
}

/// `document.title = text` on a document other than the page's: whether
/// `this` was one (and it is done). HTML §3.1.5: the `title` element's
/// children are replaced by the text; without one, one is made in `head`;
/// without a `head`, nothing.
pub(crate) fn other_document_set_title(this: &JsValue, title: &str, context: &mut Context) -> JsResult<bool> {
    let Some(object) = this.as_object() else { return Ok(false) };
    let Some(DomNode { id: Some(id) }) = node_of(&object, context) else { return Ok(false) };
    let shared = dom(context)?;
    let mut dom = shared.borrow_mut();
    if !dom.doc.contains(id) || dom.doc.other_document(id).is_none() {
        return Ok(false);
    }
    dom.generation += 1;
    let doc = &mut dom.doc;
    let existing = doc.descendants(id).find(|&n| doc.element(n).is_some_and(|e| e.is_html() && &**e.local_name() == "title"));
    let element = match existing {
        Some(t) => Some(t),
        None => doc.head_of(id).map(|head| {
            let t = doc.create_html_element("title");
            doc.append_child(head, t);
            t
        }),
    };
    if let Some(t) = element {
        doc.set_text_content(t, title);
    }
    Ok(true)
}

/// Whether `this` is a document other than the page's (it has no cookies,
/// no forms of the page, no fonts).
pub(crate) fn is_other_document(this: &JsValue, context: &mut Context) -> bool {
    let Some(object) = this.as_object() else { return false };
    let Some(DomNode { id: Some(id) }) = node_of(&object, context) else { return false };
    dom(context).is_ok_and(|shared| {
        let dom = shared.borrow();
        dom.doc.contains(id) && dom.doc.other_document(id).is_some()
    })
}

// ----- DOMImplementation -----

fn implementation(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let doc = this_document(this, context)?;
    let shared = dom(context)?;
    if let Some(o) = shared.borrow().implementations.get(&doc) {
        return Ok(o.clone().into());
    }
    let proto = global_prototype("DOMImplementation", context)?;
    let object = JsObject::from_proto_and_data(proto, Implementation { doc });
    shared.borrow_mut().implementations.insert(doc, object.clone());
    Ok(object.into())
}

fn this_implementation(this: &JsValue) -> JsResult<Implementation> {
    this.as_object().and_then(|o| o.downcast_ref::<Implementation>().map(|i| i.clone())).ok_or_else(illegal_invocation)
}

fn has_feature(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    this_implementation(this)?;
    Ok(true.into())
}

/// `createHTMLDocument(title)` (DOM §4.5.1): an HTML document with a
/// doctype, `html`, `head`, a `title` when one is given, and `body`.
fn create_html_document(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    this_implementation(this)?;
    let title = match args.first() {
        Some(v) if !v.is_undefined() => Some(v.to_string(context)?.to_std_string_escaped()),
        _ => None,
    };
    let shared = dom(context)?;
    let id = {
        let mut dom = shared.borrow_mut();
        dom.generation += 1;
        let doc = &mut dom.doc;
        let id = doc.create_document(OtherDocument {
            html: true,
            content_type: "text/html".to_owned(),
            url: None,
            quirks_mode: QuirksMode::NoQuirks,
        });
        doc.suppress_mutations();
        let doctype = doc.create_node(NodeKind::Doctype {
            name: "html".to_owned(),
            public_id: String::new(),
            system_id: String::new(),
        });
        doc.append_child(id, doctype);
        let html = doc.create_html_element("html");
        doc.append_child(id, html);
        let head = doc.create_html_element("head");
        doc.append_child(html, head);
        if let Some(title) = &title {
            let element = doc.create_html_element("title");
            doc.append_child(head, element);
            let text = doc.create_text(title.as_str());
            doc.append_child(element, text);
        }
        let body = doc.create_html_element("body");
        doc.append_child(html, body);
        doc.resume_mutations();
        id
    };
    wrap(id, context)
}

fn valid_qualified_name(qualified: &str) -> bool {
    // DOM §1.4 "validate and extract": a valid namespace prefix (not
    // empty, no ASCII white space, U+0000, `/` or `>`) and a valid
    // element local name.
    let (prefix, local) = match qualified.split_once(':') {
        Some((p, l)) => (Some(p), l),
        None => (None, qualified),
    };
    let prefix_ok = prefix.is_none_or(|p| !p.is_empty() && !p.chars().any(|c| matches!(c, '\t' | '\n' | '\u{c}' | '\r' | ' ' | '\0' | '/' | '>')));
    prefix_ok && browser_dom::custom::is_valid_element_local_name(local)
}

/// The doctype node an argument is; a non-null value that is none is a
/// `TypeError`.
fn doctype_arg(value: &JsValue, context: &mut Context) -> JsResult<Option<NodeId>> {
    if value.is_null_or_undefined() {
        return Ok(None);
    }
    let id = value.as_object().and_then(|o| node_of(&o, context)).and_then(|n| n.id);
    let shared = dom(context)?;
    let dom = shared.borrow();
    match id {
        Some(id) if dom.doc.contains(id) && matches!(dom.doc.get(id).kind, NodeKind::Doctype { .. }) => Ok(Some(id)),
        _ => Err(JsNativeError::typ().with_message("parameter 3 is not of type 'DocumentType'.").into()),
    }
}

/// Take `node` out of its parent as a script's `removeChild` does (the
/// records, the tab's notice), when it has one.
fn remove_from_parent(node: &JsValue, context: &mut Context) -> JsResult<()> {
    let Some(object) = node.as_object() else { return Ok(()) };
    let parent = object.get(js_string!("parentNode"), context)?;
    if let Some(parent) = parent.as_object() {
        let remove = parent.get(js_string!("removeChild"), context)?;
        if let Some(remove) = remove.as_callable() {
            remove.call(&parent.clone().into(), &[node.clone()], context)?;
        }
    }
    Ok(())
}

/// `createDocument(namespace, qualifiedName, doctype)` (DOM §4.5.1): an
/// XML document, with a document element when a name is given.
fn create_document(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    this_implementation(this)?;
    if args.len() < 2 {
        return Err(JsNativeError::typ()
            .with_message(format!("Failed to execute 'createDocument' on 'DOMImplementation': 2 arguments required, but only {} present.", args.len()))
            .into());
    }
    let namespace = match args.get_or_undefined(0) {
        v if v.is_null_or_undefined() => String::new(),
        v => v.to_string(context)?.to_std_string_escaped(),
    };
    let qualified = match args.get_or_undefined(1) {
        v if v.is_null() => String::new(),
        v => v.to_string(context)?.to_std_string_escaped(),
    };
    let doctype = doctype_arg(args.get_or_undefined(2), context)?;
    if !qualified.is_empty() {
        if !valid_qualified_name(&qualified) {
            return Err(dom_exception("InvalidCharacterError", &format!("'{qualified}' is not a valid qualified name"), context));
        }
        let prefix = qualified.split_once(':').map(|(p, _)| p);
        let bad = (prefix.is_some() && namespace.is_empty())
            || (prefix == Some("xml") && namespace != "http://www.w3.org/XML/1998/namespace")
            || ((prefix == Some("xmlns") || qualified == "xmlns") != (namespace == "http://www.w3.org/2000/xmlns/"));
        if bad {
            return Err(dom_exception("NamespaceError", "the qualified name and the namespace do not go together", context));
        }
    }
    if doctype.is_some() {
        remove_from_parent(args.get_or_undefined(2), context)?;
    }
    let shared = dom(context)?;
    let id = {
        let mut dom = shared.borrow_mut();
        dom.generation += 1;
        let doc = &mut dom.doc;
        let content_type = match namespace.as_str() {
            "http://www.w3.org/1999/xhtml" => "application/xhtml+xml",
            "http://www.w3.org/2000/svg" => "image/svg+xml",
            _ => "application/xml",
        };
        let id = doc.create_document(OtherDocument {
            html: false,
            content_type: content_type.to_owned(),
            url: None,
            quirks_mode: QuirksMode::NoQuirks,
        });
        doc.suppress_mutations();
        if let Some(doctype) = doctype
            && doc.parent(doctype).is_none()
        {
            doc.append_child(id, doctype);
        }
        if !qualified.is_empty() {
            let element = doc.create_element_ns(&namespace, &qualified);
            doc.append_child(id, element);
        }
        doc.resume_mutations();
        id
    };
    wrap(id, context)
}

/// `createDocumentType(name, publicId, systemId)` (DOM §4.5.1).
fn create_document_type(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let implementation = this_implementation(this)?;
    if args.len() < 3 {
        return Err(JsNativeError::typ()
            .with_message(format!("Failed to execute 'createDocumentType' on 'DOMImplementation': 3 arguments required, but only {} present.", args.len()))
            .into());
    }
    let name = args.get_or_undefined(0).to_string(context)?.to_std_string_escaped();
    let public_id = args.get_or_undefined(1).to_string(context)?.to_std_string_escaped();
    let system_id = args.get_or_undefined(2).to_string(context)?.to_std_string_escaped();
    // A valid doctype name: no ASCII white space, U+0000 or `>`.
    if name.chars().any(|c| matches!(c, '\t' | '\n' | '\u{c}' | '\r' | ' ' | '\0' | '>')) {
        return Err(dom_exception("InvalidCharacterError", &format!("'{name}' is not a valid doctype name"), context));
    }
    let shared = dom(context)?;
    let id = {
        let mut dom = shared.borrow_mut();
        dom.generation += 1;
        let id = dom.doc.create_node(NodeKind::Doctype { name, public_id, system_id });
        if let Some(owner) = implementation.doc.filter(|d| dom.doc.contains(*d)) {
            dom.doc.adopt_subtree(id, owner);
        }
        id
    };
    wrap(id, context)
}

// ----- Document members -----

fn doctype(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let node = this_document_node(this, context)?;
    let found = dom(context)?.borrow().doc.doctype_of(node);
    match found {
        Some(id) => wrap(id, context),
        None => Ok(JsValue::null()),
    }
}

/// The node an argument is, which must be one.
fn node_argument(args: &[JsValue], method: &str, context: &mut Context) -> JsResult<(JsObject, NodeId)> {
    let object = args.first().and_then(JsValue::as_object);
    let id = match &object {
        Some(o) => node_of(o, context).map(|n| match n.id {
            Some(id) => Ok(id),
            None => dom(context).map(|d| d.borrow().doc.root()),
        }),
        None => None,
    };
    match (object, id) {
        (Some(o), Some(id)) => Ok((o, id?)),
        _ => Err(JsNativeError::typ()
            .with_message(format!("Failed to execute '{method}' on 'Document': parameter 1 is not of type 'Node'."))
            .into()),
    }
}

/// The elements of the subtree at `root` are upgraded when they have a
/// definition (a node that came into the page's document).
fn upgrade_subtree(root: NodeId, context: &mut Context) -> JsResult<()> {
    let elements: Vec<NodeId> = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        if !dom.doc.contains(root) {
            return Ok(());
        }
        let mut all: Vec<NodeId> = Vec::new();
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            if dom.doc.get(n).is_element() {
                all.push(n);
            }
            let children: Vec<NodeId> = dom.doc.children(n).collect();
            stack.extend(children.into_iter().rev());
        }
        all
    };
    for element in elements {
        crate::custom::try_to_upgrade(element, context);
    }
    Ok(())
}

/// `importNode(node, deep)` (DOM §4.5): a copy of `node` whose node
/// document is this one. A document is a `NotSupportedError`.
fn import_node(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let target = this_document_node(this, context)?;
    let (object, id) = node_argument(args, "importNode", context)?;
    // A boolean, or `ImportNodeOptions` (`selfOnly`).
    let deep = match args.get_or_undefined(1) {
        v if v.is_object() => {
            let options = v.as_object().expect("checked");
            !options.get(js_string!("selfOnly"), context)?.to_boolean()
        }
        v => v.to_boolean(),
    };
    {
        let shared = dom(context)?;
        let dom = shared.borrow();
        if !dom.doc.contains(id) || matches!(dom.doc.get(id).kind, NodeKind::Document) {
            drop(dom);
            return Err(dom_exception("NotSupportedError", "a document cannot be imported", context));
        }
    }
    let clone = object.get(js_string!("cloneNode"), context)?;
    let Some(clone) = clone.as_callable() else { return Err(illegal_invocation()) };
    let copy = clone.call(&object.clone().into(), &[deep.into()], context)?;
    let copy_id = copy.as_object().and_then(|o| node_of(&o, context)).and_then(|n| n.id);
    if let Some(copy_id) = copy_id {
        let shared = dom(context)?;
        let to_page = {
            let mut dom = shared.borrow_mut();
            dom.generation += 1;
            dom.doc.adopt_subtree(copy_id, target);
            target == dom.doc.root()
        };
        if to_page {
            upgrade_subtree(copy_id, context)?;
            crate::dom::flush_images(context);
        }
    }
    Ok(copy)
}

/// `adoptNode(node)` (DOM §4.5): `node` leaves its parent and becomes
/// this document's. A document is a `NotSupportedError`.
fn adopt_node(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let target = this_document_node(this, context)?;
    let (object, id) = node_argument(args, "adoptNode", context)?;
    {
        let shared = dom(context)?;
        let dom = shared.borrow();
        if !dom.doc.contains(id) || matches!(dom.doc.get(id).kind, NodeKind::Document) {
            drop(dom);
            return Err(dom_exception("NotSupportedError", "a document cannot be adopted", context));
        }
    }
    let value: JsValue = object.into();
    remove_from_parent(&value, context)?;
    let shared = dom(context)?;
    let came = {
        let mut dom = shared.borrow_mut();
        dom.generation += 1;
        let before = dom.doc.node_document(id);
        dom.doc.adopt_subtree(id, target);
        before != target && target == dom.doc.root()
    };
    if came {
        upgrade_subtree(id, context)?;
        crate::dom::flush_images(context);
    }
    Ok(value)
}

// ----- DOMParser -----

fn parser_construct(new_target: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(target) = new_target.as_object() else {
        return Err(JsNativeError::typ().with_message("Failed to construct 'DOMParser': Please use the 'new' operator.").into());
    };
    let proto = match target.get(js_string!("prototype"), context)?.as_object() {
        Some(p) => p,
        None => global_prototype("DOMParser", context)?,
    };
    Ok(JsObject::from_proto_and_data(proto, Parser).into())
}

/// `parseFromString(string, type)` (HTML §8.5.1): an HTML document for
/// `text/html`, an XML document for the four XML types; any other type is
/// a `TypeError`. The document's URL is the page's.
fn parse_from_string(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if !this.as_object().is_some_and(|o| o.downcast_ref::<Parser>().is_some()) {
        return Err(illegal_invocation());
    }
    if args.len() < 2 {
        return Err(JsNativeError::typ()
            .with_message(format!("Failed to execute 'parseFromString' on 'DOMParser': 2 arguments required, but only {} present.", args.len()))
            .into());
    }
    let text = args.get_or_undefined(0).to_string(context)?.to_std_string_lossy();
    let kind = args.get_or_undefined(1).to_string(context)?.to_std_string_escaped();
    if !matches!(kind.as_str(), "text/html" | "text/xml" | "application/xml" | "application/xhtml+xml" | "image/svg+xml") {
        return Err(JsNativeError::typ()
            .with_message(format!(
                "Failed to execute 'parseFromString' on 'DOMParser': The provided value '{kind}' is not a valid enum value of type SupportedType."
            ))
            .into());
    }
    let url = crate::current_url(&crate::host_state(context)?.borrow().info);
    let shared = dom(context)?;
    let id = {
        let mut dom = shared.borrow_mut();
        dom.generation += 1;
        let doc = &mut dom.doc;
        doc.suppress_mutations();
        let id = if kind == "text/html" {
            let parsed = browser_dom::parse_html_str(&text);
            doc.import_document(
                &parsed,
                OtherDocument {
                    html: true,
                    content_type: kind.clone(),
                    url: Some(url),
                    quirks_mode: parsed.quirks_mode,
                },
            )
        } else {
            doc.parse_xml(
                &text,
                OtherDocument {
                    html: false,
                    content_type: kind.clone(),
                    url: Some(url),
                    quirks_mode: QuirksMode::NoQuirks,
                },
            )
        };
        doc.resume_mutations();
        id
    };
    wrap(id, context)
}

fn method(object: &JsObject, name: &str, length: usize, function: NativeFunction, context: &mut Context) -> JsResult<()> {
    let function = FunctionObjectBuilder::new(context.realm(), function).name(JsString::from(name)).length(length).build();
    object.define_property_or_throw(
        JsString::from(name),
        PropertyDescriptor::builder().value(function).writable(true).enumerable(true).configurable(true),
        context,
    )?;
    Ok(())
}

fn accessor(object: &JsObject, name: &str, function: NativeFunction, context: &mut Context) -> JsResult<()> {
    let get = getter(context, name, function);
    object.define_property_or_throw(
        JsString::from(name),
        PropertyDescriptor::builder().get(get).enumerable(true).configurable(true),
        context,
    )?;
    Ok(())
}

/// Register the interfaces and the `Document` members; after the window
/// interfaces (`HTMLDocument` must exist).
pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    let document = global_pair("Document", context)?;
    crate::window::interface("XMLDocument", Some(document.clone()), context)?;
    let implementation_proto = crate::window::interface("DOMImplementation", None, context)?;
    method(&implementation_proto, "createHTMLDocument", 0, NativeFunction::from_fn_ptr(create_html_document), context)?;
    method(&implementation_proto, "createDocument", 2, NativeFunction::from_fn_ptr(create_document), context)?;
    method(&implementation_proto, "createDocumentType", 3, NativeFunction::from_fn_ptr(create_document_type), context)?;
    method(&implementation_proto, "hasFeature", 0, NativeFunction::from_fn_ptr(has_feature), context)?;
    let (proto, _) = document;
    accessor(&proto, "implementation", NativeFunction::from_fn_ptr(implementation), context)?;
    accessor(&proto, "doctype", NativeFunction::from_fn_ptr(doctype), context)?;
    method(&proto, "importNode", 1, NativeFunction::from_fn_ptr(import_node), context)?;
    method(&proto, "adoptNode", 1, NativeFunction::from_fn_ptr(adopt_node), context)?;
    let parser_proto = crate::window::interface_with("DOMParser", None, NativeFunction::from_fn_ptr(parser_construct), context)?;
    method(&parser_proto, "parseFromString", 2, NativeFunction::from_fn_ptr(parse_from_string), context)?;
    Ok(())
}
