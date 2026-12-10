//! The members of HTML's element interfaces (roadmap 19b): the content
//! attributes each reflects (HTML §2.6.1's kinds, in one table), the
//! collections (`rows`, `cells`, `labels`, ...), the constraint
//! validation API (§4.10.20), the text selection API (§4.10.19), the
//! number and date members of `input`, and, written in script over those
//! and installed as native functions, the tree-editing members (`table`,
//! `select`, `dialog`, `meter`, `progress`, `output`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::LazyLock;

use boa_engine::job::{Job, NativeJob, TimeoutJob};
use boa_engine::object::FunctionObjectBuilder;
use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsArgs, JsData, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, Source, js_string};
use boa_gc::{Finalize, Trace};
use browser_dom::forms::{InputType, number_to_string, parse_date_string, parse_float, parse_month_string, parse_time_string, parse_week_string};
use browser_dom::{Document, NodeId};

use crate::dom::{CollectionKind, DomNode, collection_proxy, dom, dom_exception, flush_images, illegal_invocation, node_id_of, string_replace_all, token_list_for, wrap, write_attribute};
use crate::events::{EventTargetRef, UiEventInit};
use crate::{getter, host_state, js_str, setter};

fn type_error(message: impl Into<String>) -> JsError {
    JsNativeError::typ().with_message(message.into()).into()
}

// ----- state -----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    None,
    Forward,
    Backward,
}

/// A script's change of a text control's selection, for the tab: byte
/// offsets into the control's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSelection {
    pub node: NodeId,
    pub start: usize,
    pub end: usize,
    pub backward: bool,
}

#[derive(Default)]
pub(crate) struct MembersState {
    collections: HashMap<(NodeId, Special), JsObject>,
    validity: HashMap<NodeId, JsObject>,
    /// `setCustomValidity`'s messages.
    custom: HashMap<NodeId, String>,
    /// Text selections in UTF-16 code units.
    selections: HashMap<NodeId, (u32, u32, Direction)>,
    /// The focused text control's selection as the tab has it (anchor and
    /// caret, in bytes), until a script reads it.
    tab_selection: Option<(NodeId, usize, usize)>,
    selection_change: Option<TextSelection>,
    /// `dialog.returnValue`.
    return_values: HashMap<NodeId, String>,
    /// Elements set through an element-reflecting member.
    explicit: HashMap<(NodeId, &'static str), NodeId>,
    /// The engine's own `RegExp.prototype.exec` and
    /// `Date.prototype.getTime`.
    exec: Option<JsObject>,
    get_time: Option<JsObject>,
}

type SharedMembers = Rc<RefCell<MembersState>>;

fn state(context: &mut Context) -> JsResult<SharedMembers> {
    context
        .get_data::<SharedMembers>()
        .cloned()
        .ok_or_else(|| JsNativeError::error().with_message("no element members").into())
}

/// The tab's selection in the focused text control, before a task.
pub(crate) fn set_tab_selection(context: &Context, selection: Option<(NodeId, usize, usize)>) {
    let Some(shared) = context.get_data::<SharedMembers>() else { return };
    shared.borrow_mut().tab_selection = selection;
}

/// The selection a script left in `node` (whose text is `text`), for the
/// tab when the control gets focus.
pub(crate) fn stored_selection(context: &Context, node: NodeId, text: &str) -> Option<TextSelection> {
    let shared = context.get_data::<SharedMembers>()?;
    let (start, end, direction) = shared.borrow().selections.get(&node).copied()?;
    let end = bytes_of(text, end);
    Some(TextSelection { node, start: bytes_of(text, start).min(end), end, backward: direction == Direction::Backward })
}

pub(crate) fn take_selection_change(context: &Context) -> Option<TextSelection> {
    context.get_data::<SharedMembers>()?.borrow_mut().selection_change.take()
}

/// `dialog.returnValue` as a form's `method=dialog` submission sets it.
pub(crate) fn set_return_value(dialog: NodeId, value: String, context: &mut Context) {
    if let Ok(shared) = state(context) {
        shared.borrow_mut().return_values.insert(dialog, value);
    }
}

// ----- tree helpers -----

fn html_is(doc: &Document, id: NodeId, name: &str) -> bool {
    doc.element(id).is_some_and(|e| e.is_html() && &*e.name.local == name)
}

fn html_local(doc: &Document, id: NodeId) -> Option<&str> {
    doc.element(id).filter(|e| e.is_html()).map(|e| &*e.name.local)
}

fn attr_of<'a>(doc: &'a Document, id: NodeId, name: &str) -> Option<&'a str> {
    doc.element(id).and_then(|e| e.attr_ns("", name))
}

/// The root of `id`'s tree.
fn root_of(doc: &Document, id: NodeId) -> NodeId {
    doc.ancestors(id).last().unwrap_or(id)
}

/// The first element of `id`'s tree with this `id` attribute.
fn by_id(doc: &Document, from: NodeId, wanted: &str) -> Option<NodeId> {
    if wanted.is_empty() {
        return None;
    }
    doc.descendants(root_of(doc, from)).find(|&d| doc.element(d).is_some_and(|e| e.id() == Some(wanted)))
}

/// HTML's labelable elements.
fn labelable(doc: &Document, id: NodeId) -> bool {
    match html_local(doc, id) {
        Some("button" | "meter" | "output" | "progress" | "select" | "textarea") => true,
        Some("input") => doc.input_type(id) != Some(InputType::Hidden),
        _ => false,
    }
}

/// A label's labeled control (HTML §4.10.4).
fn labeled_control(doc: &Document, label: NodeId) -> Option<NodeId> {
    match attr_of(doc, label, "for") {
        Some(target) => by_id(doc, label, target).filter(|&c| labelable(doc, c)),
        None => doc.descendants(label).find(|&d| d != label && labelable(doc, d)),
    }
}

// ----- collections -----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Special {
    TableRows,
    TBodies,
    SectionRows,
    RowCells,
    MapAreas,
    SelectedOptions,
    FieldsetElements,
    DatalistOptions,
    Labels,
}

pub(crate) fn special_members(doc: &Document, id: NodeId, which: Special) -> Vec<NodeId> {
    let kids = |of: NodeId, name: &'static str| doc.children(of).filter(move |&c| html_is(doc, c, name));
    match which {
        Special::TableRows => {
            let mut rows = Vec::new();
            for head in kids(id, "thead") {
                rows.extend(kids(head, "tr"));
            }
            for child in doc.children(id) {
                if html_is(doc, child, "tr") {
                    rows.push(child);
                } else if html_is(doc, child, "tbody") {
                    rows.extend(kids(child, "tr"));
                }
            }
            for foot in kids(id, "tfoot") {
                rows.extend(kids(foot, "tr"));
            }
            rows
        }
        Special::TBodies => kids(id, "tbody").collect(),
        Special::SectionRows => kids(id, "tr").collect(),
        Special::RowCells => doc.children(id).filter(|&c| html_is(doc, c, "td") || html_is(doc, c, "th")).collect(),
        Special::MapAreas => doc.descendants(id).filter(|&d| html_is(doc, d, "area")).collect(),
        Special::SelectedOptions => doc.list_of_options(id).into_iter().filter(|&o| doc.option_selectedness(o)).collect(),
        Special::FieldsetElements => doc.descendants(id).filter(|&d| d != id && doc.is_listed(d)).collect(),
        Special::DatalistOptions => doc.descendants(id).filter(|&d| html_is(doc, d, "option")).collect(),
        Special::Labels => doc
            .descendants(root_of(doc, id))
            .filter(|&d| html_is(doc, d, "label") && labeled_control(doc, d) == Some(id))
            .collect(),
    }
}

fn collection(id: NodeId, which: Special, context: &mut Context) -> JsResult<JsValue> {
    let shared = state(context)?;
    if let Some(o) = shared.borrow().collections.get(&(id, which)) {
        return Ok(o.clone().into());
    }
    let value = collection_proxy(CollectionKind::Special(DomNode { id: Some(id) }, which), context)?;
    if let Some(o) = value.as_object() {
        shared.borrow_mut().collections.insert((id, which), o.clone());
    }
    Ok(value)
}

// ----- the reflecting members -----

#[derive(Debug, Clone, Copy)]
enum Kind {
    Text,
    /// `[LegacyNullToEmptyString]`.
    NullEmpty,
    Flag,
    /// A URL, absolute; as written when it does not parse.
    Url,
    /// A URL that is the document's when missing or empty (`action`).
    UrlOrDocument,
    /// `base.href`: against the document's URL; the document base URL
    /// when missing.
    BaseHref,
    /// Limited to known values: the keywords, what it is when missing,
    /// what it is when invalid.
    Keyword(&'static [&'static str], &'static str, &'static str),
    CrossOrigin,
    Long(i32),
    Unsigned(u32),
    /// Limited to only positive numbers with fallback.
    Positive(u32),
    /// Limited to only positive numbers: zero throws.
    PositiveStrict(u32),
    /// Limited to only non-negative numbers: a negative throws; -1 when
    /// missing.
    NonNegative,
    /// Clamped to a range, with a default.
    Clamped(u32, u32, u32),
    Tokens(Option<&'static [&'static str]>),
    /// A fixed string, read-only.
    Const(&'static str),
    InputType,
    SelectType,
    /// `command`: a known keyword, a custom `--name`, else empty.
    Command,
}

use Kind::{Flag as F, NullEmpty as NE, Text as T, Url as U};

const REFERRER: Kind = Kind::Keyword(
    &["no-referrer", "no-referrer-when-downgrade", "same-origin", "origin", "strict-origin", "origin-when-cross-origin", "strict-origin-when-cross-origin", "unsafe-url"],
    "",
    "",
);
const URLENCODED: &str = "application/x-www-form-urlencoded";
const ENCTYPES: &[&str] = &[URLENCODED, "multipart/form-data", "text/plain"];
const METHODS: &[&str] = &["get", "post", "dialog"];
const FORM_ENCTYPE: Kind = Kind::Keyword(ENCTYPES, "", URLENCODED);
const FORM_METHOD: Kind = Kind::Keyword(METHODS, "", "get");
const LOADING: Kind = Kind::Keyword(&["lazy", "eager"], "eager", "eager");
const PRIORITY: Kind = Kind::Keyword(&["high", "low", "auto"], "auto", "auto");
const POPOVER_ACTION: Kind = Kind::Keyword(&["toggle", "show", "hide"], "toggle", "toggle");
const HYPERLINK_REL: Kind = Kind::Tokens(Some(&["noreferrer", "noopener", "opener"]));
const LINK_REL: Kind = Kind::Tokens(Some(&[
    "alternate", "dns-prefetch", "expect", "icon", "manifest", "modulepreload", "next", "pingback", "preconnect", "prefetch", "preload", "search", "stylesheet",
]));
const SANDBOX: Kind = Kind::Tokens(Some(&[
    "allow-downloads",
    "allow-forms",
    "allow-modals",
    "allow-orientation-lock",
    "allow-pointer-lock",
    "allow-popups",
    "allow-popups-to-escape-sandbox",
    "allow-presentation",
    "allow-same-origin",
    "allow-scripts",
    "allow-top-navigation",
    "allow-top-navigation-by-user-activation",
    "allow-top-navigation-to-custom-protocols",
]));
const BLOCKING: Kind = Kind::Tokens(Some(&["render"]));
const AS: Kind = Kind::Keyword(
    &[
        "audio", "audioworklet", "document", "embed", "fetch", "font", "frame", "iframe", "image", "json", "manifest", "object", "paintworklet", "report", "script",
        "serviceworker", "sharedworker", "style", "track", "video", "webidentity", "worker", "xslt",
    ],
    "",
    "",
);

/// The interface, the member, its content attribute, how it reflects.
type Row = (&'static str, &'static str, &'static str, Kind);

const ROWS: &[Row] = &[
    ("HTMLAnchorElement", "relList", "rel", HYPERLINK_REL),
    ("HTMLAreaElement", "relList", "rel", HYPERLINK_REL),
    ("HTMLBaseElement", "href", "href", Kind::BaseHref),
    ("HTMLBaseElement", "target", "target", T),
    ("HTMLBodyElement", "text", "text", NE),
    ("HTMLBodyElement", "link", "link", NE),
    ("HTMLBodyElement", "vLink", "vlink", NE),
    ("HTMLBodyElement", "aLink", "alink", NE),
    ("HTMLBodyElement", "bgColor", "bgcolor", NE),
    ("HTMLBodyElement", "background", "background", T),
    ("HTMLBRElement", "clear", "clear", T),
    ("HTMLButtonElement", "disabled", "disabled", F),
    ("HTMLButtonElement", "formAction", "formaction", Kind::UrlOrDocument),
    ("HTMLButtonElement", "formEnctype", "formenctype", FORM_ENCTYPE),
    ("HTMLButtonElement", "formMethod", "formmethod", FORM_METHOD),
    ("HTMLButtonElement", "formNoValidate", "formnovalidate", F),
    ("HTMLButtonElement", "formTarget", "formtarget", T),
    ("HTMLButtonElement", "name", "name", T),
    ("HTMLButtonElement", "type", "type", Kind::Keyword(&["submit", "reset", "button"], "submit", "submit")),
    ("HTMLButtonElement", "value", "value", T),
    ("HTMLButtonElement", "popoverTargetAction", "popovertargetaction", POPOVER_ACTION),
    ("HTMLButtonElement", "command", "command", Kind::Command),
    ("HTMLCanvasElement", "width", "width", Kind::Unsigned(300)),
    ("HTMLCanvasElement", "height", "height", Kind::Unsigned(150)),
    ("HTMLDataElement", "value", "value", T),
    ("HTMLDetailsElement", "name", "name", T),
    ("HTMLDetailsElement", "open", "open", F),
    ("HTMLDialogElement", "open", "open", F),
    ("HTMLDirectoryElement", "compact", "compact", F),
    ("HTMLDivElement", "align", "align", T),
    ("HTMLDListElement", "compact", "compact", F),
    ("HTMLEmbedElement", "src", "src", U),
    ("HTMLEmbedElement", "type", "type", T),
    ("HTMLEmbedElement", "width", "width", T),
    ("HTMLEmbedElement", "height", "height", T),
    ("HTMLEmbedElement", "align", "align", T),
    ("HTMLEmbedElement", "name", "name", T),
    ("HTMLFieldSetElement", "disabled", "disabled", F),
    ("HTMLFieldSetElement", "name", "name", T),
    ("HTMLFieldSetElement", "type", "", Kind::Const("fieldset")),
    ("HTMLFontElement", "color", "color", NE),
    ("HTMLFontElement", "face", "face", T),
    ("HTMLFontElement", "size", "size", T),
    ("HTMLFormElement", "acceptCharset", "accept-charset", T),
    ("HTMLFormElement", "action", "action", Kind::UrlOrDocument),
    ("HTMLFormElement", "autocomplete", "autocomplete", Kind::Keyword(&["on", "off"], "on", "on")),
    ("HTMLFormElement", "enctype", "enctype", Kind::Keyword(ENCTYPES, URLENCODED, URLENCODED)),
    ("HTMLFormElement", "encoding", "enctype", Kind::Keyword(ENCTYPES, URLENCODED, URLENCODED)),
    ("HTMLFormElement", "method", "method", Kind::Keyword(METHODS, "get", "get")),
    ("HTMLFormElement", "name", "name", T),
    ("HTMLFormElement", "noValidate", "novalidate", F),
    ("HTMLFormElement", "target", "target", T),
    ("HTMLFormElement", "rel", "rel", T),
    ("HTMLFormElement", "relList", "rel", HYPERLINK_REL),
    ("HTMLFrameElement", "name", "name", T),
    ("HTMLFrameElement", "scrolling", "scrolling", T),
    ("HTMLFrameElement", "src", "src", U),
    ("HTMLFrameElement", "frameBorder", "frameborder", T),
    ("HTMLFrameElement", "longDesc", "longdesc", U),
    ("HTMLFrameElement", "noResize", "noresize", F),
    ("HTMLFrameElement", "marginHeight", "marginheight", NE),
    ("HTMLFrameElement", "marginWidth", "marginwidth", NE),
    ("HTMLFrameSetElement", "cols", "cols", T),
    ("HTMLFrameSetElement", "rows", "rows", T),
    ("HTMLHeadingElement", "align", "align", T),
    ("HTMLHRElement", "align", "align", T),
    ("HTMLHRElement", "color", "color", T),
    ("HTMLHRElement", "noShade", "noshade", F),
    ("HTMLHRElement", "size", "size", T),
    ("HTMLHRElement", "width", "width", T),
    ("HTMLHtmlElement", "version", "version", T),
    ("HTMLIFrameElement", "src", "src", U),
    ("HTMLIFrameElement", "srcdoc", "srcdoc", T),
    ("HTMLIFrameElement", "name", "name", T),
    ("HTMLIFrameElement", "sandbox", "sandbox", SANDBOX),
    ("HTMLIFrameElement", "allow", "allow", T),
    ("HTMLIFrameElement", "allowFullscreen", "allowfullscreen", F),
    ("HTMLIFrameElement", "width", "width", T),
    ("HTMLIFrameElement", "height", "height", T),
    ("HTMLIFrameElement", "referrerPolicy", "referrerpolicy", REFERRER),
    ("HTMLIFrameElement", "loading", "loading", LOADING),
    ("HTMLIFrameElement", "align", "align", T),
    ("HTMLIFrameElement", "scrolling", "scrolling", T),
    ("HTMLIFrameElement", "frameBorder", "frameborder", T),
    ("HTMLIFrameElement", "longDesc", "longdesc", U),
    ("HTMLIFrameElement", "marginHeight", "marginheight", NE),
    ("HTMLIFrameElement", "marginWidth", "marginwidth", NE),
    ("HTMLInputElement", "accept", "accept", T),
    ("HTMLInputElement", "alt", "alt", T),
    ("HTMLInputElement", "autocomplete", "autocomplete", T),
    ("HTMLInputElement", "defaultChecked", "checked", F),
    ("HTMLInputElement", "dirName", "dirname", T),
    ("HTMLInputElement", "disabled", "disabled", F),
    ("HTMLInputElement", "formAction", "formaction", Kind::UrlOrDocument),
    ("HTMLInputElement", "formEnctype", "formenctype", FORM_ENCTYPE),
    ("HTMLInputElement", "formMethod", "formmethod", FORM_METHOD),
    ("HTMLInputElement", "formNoValidate", "formnovalidate", F),
    ("HTMLInputElement", "formTarget", "formtarget", T),
    ("HTMLInputElement", "max", "max", T),
    ("HTMLInputElement", "maxLength", "maxlength", Kind::NonNegative),
    ("HTMLInputElement", "min", "min", T),
    ("HTMLInputElement", "minLength", "minlength", Kind::NonNegative),
    ("HTMLInputElement", "multiple", "multiple", F),
    ("HTMLInputElement", "name", "name", T),
    ("HTMLInputElement", "pattern", "pattern", T),
    ("HTMLInputElement", "placeholder", "placeholder", T),
    ("HTMLInputElement", "readOnly", "readonly", F),
    ("HTMLInputElement", "required", "required", F),
    ("HTMLInputElement", "size", "size", Kind::PositiveStrict(20)),
    ("HTMLInputElement", "src", "src", U),
    ("HTMLInputElement", "step", "step", T),
    ("HTMLInputElement", "type", "type", Kind::InputType),
    ("HTMLInputElement", "defaultValue", "value", T),
    ("HTMLInputElement", "align", "align", T),
    ("HTMLInputElement", "useMap", "usemap", T),
    ("HTMLInputElement", "popoverTargetAction", "popovertargetaction", POPOVER_ACTION),
    ("HTMLLabelElement", "htmlFor", "for", T),
    ("HTMLLegendElement", "align", "align", T),
    ("HTMLLIElement", "value", "value", Kind::Long(0)),
    ("HTMLLIElement", "type", "type", T),
    ("HTMLLinkElement", "href", "href", U),
    ("HTMLLinkElement", "crossOrigin", "crossorigin", Kind::CrossOrigin),
    ("HTMLLinkElement", "rel", "rel", T),
    ("HTMLLinkElement", "as", "as", AS),
    ("HTMLLinkElement", "relList", "rel", LINK_REL),
    ("HTMLLinkElement", "media", "media", T),
    ("HTMLLinkElement", "integrity", "integrity", T),
    ("HTMLLinkElement", "hreflang", "hreflang", T),
    ("HTMLLinkElement", "type", "type", T),
    ("HTMLLinkElement", "sizes", "sizes", Kind::Tokens(None)),
    ("HTMLLinkElement", "imageSrcset", "imagesrcset", T),
    ("HTMLLinkElement", "imageSizes", "imagesizes", T),
    ("HTMLLinkElement", "referrerPolicy", "referrerpolicy", REFERRER),
    ("HTMLLinkElement", "blocking", "blocking", BLOCKING),
    ("HTMLLinkElement", "disabled", "disabled", F),
    ("HTMLLinkElement", "fetchPriority", "fetchpriority", PRIORITY),
    ("HTMLLinkElement", "charset", "charset", T),
    ("HTMLLinkElement", "rev", "rev", T),
    ("HTMLLinkElement", "target", "target", T),
    ("HTMLMapElement", "name", "name", T),
    ("HTMLMarqueeElement", "behavior", "behavior", T),
    ("HTMLMarqueeElement", "bgColor", "bgcolor", T),
    ("HTMLMarqueeElement", "direction", "direction", T),
    ("HTMLMarqueeElement", "height", "height", T),
    ("HTMLMarqueeElement", "hspace", "hspace", Kind::Unsigned(0)),
    ("HTMLMarqueeElement", "loop", "loop", Kind::Long(-1)),
    ("HTMLMarqueeElement", "scrollAmount", "scrollamount", Kind::Unsigned(6)),
    ("HTMLMarqueeElement", "scrollDelay", "scrolldelay", Kind::Unsigned(85)),
    ("HTMLMarqueeElement", "trueSpeed", "truespeed", F),
    ("HTMLMarqueeElement", "vspace", "vspace", Kind::Unsigned(0)),
    ("HTMLMarqueeElement", "width", "width", T),
    ("HTMLMenuElement", "compact", "compact", F),
    ("HTMLMetaElement", "name", "name", T),
    ("HTMLMetaElement", "httpEquiv", "http-equiv", T),
    ("HTMLMetaElement", "content", "content", T),
    ("HTMLMetaElement", "media", "media", T),
    ("HTMLMetaElement", "scheme", "scheme", T),
    ("HTMLModElement", "cite", "cite", U),
    ("HTMLModElement", "dateTime", "datetime", T),
    ("HTMLObjectElement", "data", "data", U),
    ("HTMLObjectElement", "type", "type", T),
    ("HTMLObjectElement", "name", "name", T),
    ("HTMLObjectElement", "width", "width", T),
    ("HTMLObjectElement", "height", "height", T),
    ("HTMLObjectElement", "align", "align", T),
    ("HTMLObjectElement", "archive", "archive", T),
    ("HTMLObjectElement", "code", "code", T),
    ("HTMLObjectElement", "declare", "declare", F),
    ("HTMLObjectElement", "hspace", "hspace", Kind::Unsigned(0)),
    ("HTMLObjectElement", "standby", "standby", T),
    ("HTMLObjectElement", "vspace", "vspace", Kind::Unsigned(0)),
    ("HTMLObjectElement", "codeBase", "codebase", U),
    ("HTMLObjectElement", "codeType", "codetype", T),
    ("HTMLObjectElement", "useMap", "usemap", T),
    ("HTMLObjectElement", "border", "border", NE),
    ("HTMLOListElement", "reversed", "reversed", F),
    ("HTMLOListElement", "type", "type", T),
    ("HTMLOListElement", "compact", "compact", F),
    ("HTMLOptGroupElement", "disabled", "disabled", F),
    ("HTMLOptGroupElement", "label", "label", T),
    ("HTMLOptionElement", "disabled", "disabled", F),
    ("HTMLOptionElement", "defaultSelected", "selected", F),
    ("HTMLOutputElement", "htmlFor", "for", Kind::Tokens(None)),
    ("HTMLOutputElement", "name", "name", T),
    ("HTMLOutputElement", "type", "", Kind::Const("output")),
    ("HTMLParagraphElement", "align", "align", T),
    ("HTMLParamElement", "name", "name", T),
    ("HTMLParamElement", "value", "value", T),
    ("HTMLParamElement", "type", "type", T),
    ("HTMLParamElement", "valueType", "valuetype", T),
    ("HTMLPreElement", "width", "width", Kind::Long(0)),
    ("HTMLQuoteElement", "cite", "cite", U),
    ("HTMLScriptElement", "blocking", "blocking", BLOCKING),
    ("HTMLSelectElement", "autocomplete", "autocomplete", T),
    ("HTMLSelectElement", "disabled", "disabled", F),
    ("HTMLSelectElement", "multiple", "multiple", F),
    ("HTMLSelectElement", "name", "name", T),
    ("HTMLSelectElement", "required", "required", F),
    ("HTMLSelectElement", "size", "size", Kind::Unsigned(0)),
    ("HTMLSelectElement", "type", "", Kind::SelectType),
    ("HTMLSlotElement", "name", "name", T),
    ("HTMLSourceElement", "src", "src", U),
    ("HTMLSourceElement", "type", "type", T),
    ("HTMLSourceElement", "srcset", "srcset", T),
    ("HTMLSourceElement", "sizes", "sizes", T),
    ("HTMLSourceElement", "media", "media", T),
    ("HTMLSourceElement", "width", "width", Kind::Unsigned(0)),
    ("HTMLSourceElement", "height", "height", Kind::Unsigned(0)),
    ("HTMLStyleElement", "media", "media", T),
    ("HTMLStyleElement", "blocking", "blocking", BLOCKING),
    ("HTMLStyleElement", "type", "type", T),
    ("HTMLTableCaptionElement", "align", "align", T),
    ("HTMLTableCellElement", "colSpan", "colspan", Kind::Clamped(1, 1000, 1)),
    ("HTMLTableCellElement", "rowSpan", "rowspan", Kind::Clamped(0, 65534, 1)),
    ("HTMLTableCellElement", "headers", "headers", T),
    ("HTMLTableCellElement", "scope", "scope", Kind::Keyword(&["row", "col", "rowgroup", "colgroup"], "", "")),
    ("HTMLTableCellElement", "abbr", "abbr", T),
    ("HTMLTableCellElement", "align", "align", T),
    ("HTMLTableCellElement", "axis", "axis", T),
    ("HTMLTableCellElement", "height", "height", T),
    ("HTMLTableCellElement", "width", "width", T),
    ("HTMLTableCellElement", "ch", "char", T),
    ("HTMLTableCellElement", "chOff", "charoff", T),
    ("HTMLTableCellElement", "noWrap", "nowrap", F),
    ("HTMLTableCellElement", "vAlign", "valign", T),
    ("HTMLTableCellElement", "bgColor", "bgcolor", NE),
    ("HTMLTableColElement", "span", "span", Kind::Clamped(1, 1000, 1)),
    ("HTMLTableColElement", "align", "align", T),
    ("HTMLTableColElement", "ch", "char", T),
    ("HTMLTableColElement", "chOff", "charoff", T),
    ("HTMLTableColElement", "vAlign", "valign", T),
    ("HTMLTableColElement", "width", "width", T),
    ("HTMLTableElement", "align", "align", T),
    ("HTMLTableElement", "border", "border", T),
    ("HTMLTableElement", "frame", "frame", T),
    ("HTMLTableElement", "rules", "rules", T),
    ("HTMLTableElement", "summary", "summary", T),
    ("HTMLTableElement", "width", "width", T),
    ("HTMLTableElement", "bgColor", "bgcolor", NE),
    ("HTMLTableElement", "cellPadding", "cellpadding", NE),
    ("HTMLTableElement", "cellSpacing", "cellspacing", NE),
    ("HTMLTableRowElement", "align", "align", T),
    ("HTMLTableRowElement", "ch", "char", T),
    ("HTMLTableRowElement", "chOff", "charoff", T),
    ("HTMLTableRowElement", "vAlign", "valign", T),
    ("HTMLTableRowElement", "bgColor", "bgcolor", NE),
    ("HTMLTableSectionElement", "align", "align", T),
    ("HTMLTableSectionElement", "ch", "char", T),
    ("HTMLTableSectionElement", "chOff", "charoff", T),
    ("HTMLTableSectionElement", "vAlign", "valign", T),
    ("HTMLTemplateElement", "shadowRootMode", "shadowrootmode", Kind::Keyword(&["open", "closed"], "", "")),
    ("HTMLTemplateElement", "shadowRootDelegatesFocus", "shadowrootdelegatesfocus", F),
    ("HTMLTemplateElement", "shadowRootClonable", "shadowrootclonable", F),
    ("HTMLTemplateElement", "shadowRootSerializable", "shadowrootserializable", F),
    ("HTMLTextAreaElement", "autocomplete", "autocomplete", T),
    ("HTMLTextAreaElement", "cols", "cols", Kind::Positive(20)),
    ("HTMLTextAreaElement", "dirName", "dirname", T),
    ("HTMLTextAreaElement", "disabled", "disabled", F),
    ("HTMLTextAreaElement", "maxLength", "maxlength", Kind::NonNegative),
    ("HTMLTextAreaElement", "minLength", "minlength", Kind::NonNegative),
    ("HTMLTextAreaElement", "name", "name", T),
    ("HTMLTextAreaElement", "placeholder", "placeholder", T),
    ("HTMLTextAreaElement", "readOnly", "readonly", F),
    ("HTMLTextAreaElement", "required", "required", F),
    ("HTMLTextAreaElement", "rows", "rows", Kind::Positive(2)),
    ("HTMLTextAreaElement", "wrap", "wrap", T),
    ("HTMLTextAreaElement", "type", "", Kind::Const("textarea")),
    ("HTMLTimeElement", "dateTime", "datetime", T),
    ("HTMLTrackElement", "kind", "kind", Kind::Keyword(&["subtitles", "captions", "descriptions", "chapters", "metadata"], "subtitles", "metadata")),
    ("HTMLTrackElement", "src", "src", U),
    ("HTMLTrackElement", "srclang", "srclang", T),
    ("HTMLTrackElement", "label", "label", T),
    ("HTMLTrackElement", "default", "default", F),
    ("HTMLUListElement", "compact", "compact", F),
    ("HTMLUListElement", "type", "type", T),
];

const COMMANDS: &[&str] = &["toggle-popover", "show-popover", "hide-popover", "close", "request-close", "show-modal"];

/// The node a member was called on, when it is an HTML element with this
/// interface.
fn element_of(this: &JsValue, interface: &str, context: &mut Context) -> JsResult<NodeId> {
    let id = node_id_of(this, context)?.ok_or_else(illegal_invocation)?;
    let shared = dom(context)?;
    let dom = shared.borrow();
    match dom.doc.element(id) {
        Some(e) if e.is_html() && crate::elements::interface_for(&e.name.local) == interface => Ok(id),
        _ => Err(illegal_invocation()),
    }
}

fn attribute(id: NodeId, name: &str, context: &mut Context) -> JsResult<Option<String>> {
    Ok(attr_of(&dom(context)?.borrow().doc, id, name).map(str::to_owned))
}

/// Write (or with `None` remove) a content attribute, as `setAttribute`.
fn write(id: NodeId, name: &str, value: Option<&str>, context: &mut Context) -> JsResult<JsValue> {
    crate::custom::with_reactions(context, |context| {
        let shared = dom(context)?;
        write_attribute(&mut shared.borrow_mut(), id, "", None, name, value);
        flush_images(context);
        crate::observers::drain(context);
        Ok(JsValue::undefined())
    })
}

fn document_url(context: &mut Context) -> JsResult<url::Url> {
    let host = host_state(context)?;
    let url = crate::current_url(&host.borrow().info);
    Ok(url)
}

fn resolve(raw: &str, context: &mut Context) -> JsResult<Option<url::Url>> {
    Ok(match crate::fetch::api_base_url(context)? {
        Some(base) => base.join(raw).ok(),
        None => url::Url::parse(raw).ok(),
    })
}

const INT_MAX: i64 = i32::MAX as i64;

fn integer(value: Option<&str>) -> Option<i64> {
    value.and_then(browser_dom::parse_html_integer)
}

fn reflect_get(this: &JsValue, _: &[JsValue], index: &usize, context: &mut Context) -> JsResult<JsValue> {
    let (interface, _, name, kind) = ROWS[*index];
    let id = element_of(this, interface, context)?;
    let value = attribute(id, name, context)?;
    let number = integer(value.as_deref());
    Ok(match kind {
        Kind::Text | Kind::NullEmpty => js_str(value.as_deref().unwrap_or_default()),
        Kind::Flag => value.is_some().into(),
        // An element of a document other than the page's resolves
        // against that document's base URL and URL.
        Kind::Url | Kind::UrlOrDocument | Kind::BaseHref if !crate::dom::dom(context)?.borrow().doc.in_page_document(id) => {
            let (base, url) = {
                let shared = crate::dom::dom(context)?;
                let dom = shared.borrow();
                (dom.doc.node_base_url(id), dom.doc.node_document_url(id))
            };
            let join = |base: &Option<url::Url>, raw: &str| match base {
                Some(b) => b.join(raw).ok(),
                None => url::Url::parse(raw).ok(),
            };
            let text = |u: &Option<url::Url>| u.as_ref().map_or_else(|| "about:blank".to_owned(), |u| u.to_string());
            match (kind, value) {
                (Kind::UrlOrDocument, None) => js_str(&text(&url)),
                (Kind::UrlOrDocument, Some(raw)) if raw.is_empty() => js_str(&text(&url)),
                (Kind::BaseHref, None) => js_str(&text(&base)),
                (Kind::BaseHref, Some(raw)) => js_str(&join(&url, &raw).map_or(raw, |u| u.to_string())),
                (_, Some(raw)) => js_str(&join(&base, &raw).map_or(raw, |u| u.to_string())),
                (_, None) => js_str(""),
            }
        }
        Kind::Url => match value {
            None => js_str(""),
            Some(raw) => js_str(&resolve(&raw, context)?.map_or(raw, |u| u.to_string())),
        },
        Kind::UrlOrDocument => match value.filter(|v| !v.is_empty()) {
            None => js_str(document_url(context)?.as_str()),
            Some(raw) => js_str(&resolve(&raw, context)?.map_or(raw, |u| u.to_string())),
        },
        Kind::BaseHref => match value {
            None => js_str(&crate::fetch::api_base_url(context)?.map_or(String::new(), |u| u.to_string())),
            Some(raw) => js_str(&document_url(context)?.join(&raw).map_or(raw, |u| u.to_string())),
        },
        Kind::Keyword(known, missing, invalid) => js_str(match &value {
            None => missing,
            Some(v) => known.iter().find(|k| k.eq_ignore_ascii_case(v)).copied().unwrap_or(invalid),
        }),
        Kind::CrossOrigin => match value {
            None => JsValue::null(),
            Some(v) if v.eq_ignore_ascii_case("use-credentials") => js_str("use-credentials"),
            Some(_) => js_str("anonymous"),
        },
        Kind::Long(default) => number.and_then(|n| i32::try_from(n).ok()).unwrap_or(default).into(),
        Kind::Unsigned(default) => number.filter(|n| (0..=INT_MAX).contains(n)).map_or(f64::from(default), |n| n as f64).into(),
        Kind::Positive(default) | Kind::PositiveStrict(default) => number.filter(|n| (1..=INT_MAX).contains(n)).map_or(f64::from(default), |n| n as f64).into(),
        Kind::NonNegative => number.filter(|n| (0..=INT_MAX).contains(n)).map_or(-1.0, |n| n as f64).into(),
        Kind::Clamped(min, max, default) => number
            .filter(|n| *n >= 0)
            .map_or(f64::from(default), |n| n.clamp(i64::from(min), i64::from(max)) as f64)
            .into(),
        Kind::Tokens(supported) => return token_list_for(id, name, supported, context),
        Kind::Const(text) => js_str(text),
        Kind::InputType => js_str(InputType::from_attr(value.as_deref()).as_str()),
        Kind::SelectType => js_str(if attribute(id, "multiple", context)?.is_some() { "select-multiple" } else { "select-one" }),
        Kind::Command => js_str(&match value {
            None => String::new(),
            Some(v) if v.starts_with("--") => v,
            Some(v) => COMMANDS.iter().find(|k| k.eq_ignore_ascii_case(&v)).map_or(String::new(), |k| (*k).to_owned()),
        }),
    })
}

fn index_size(what: &str, context: &mut Context) -> JsError {
    dom_exception("IndexSizeError", what, context)
}

fn reflect_set(this: &JsValue, args: &[JsValue], index: &usize, context: &mut Context) -> JsResult<JsValue> {
    let (interface, member, name, kind) = ROWS[*index];
    let id = element_of(this, interface, context)?;
    let given = args.get_or_undefined(0);
    let text = |context: &mut Context| -> JsResult<String> { Ok(given.to_string(context)?.to_std_string_escaped()) };
    let unsigned = |context: &mut Context| -> JsResult<i64> { Ok(i64::from(given.to_u32(context)?)) };
    let value: Option<String> = match kind {
        Kind::Text | Kind::Url | Kind::UrlOrDocument | Kind::BaseHref | Kind::Keyword(..) | Kind::InputType | Kind::Tokens(_) | Kind::Command => Some(text(context)?),
        Kind::NullEmpty => Some(if given.is_null() { String::new() } else { text(context)? }),
        Kind::Flag => given.to_boolean().then(String::new),
        Kind::CrossOrigin => {
            if given.is_null() { None } else { Some(text(context)?) }
        }
        Kind::Long(_) => Some(given.to_i32(context)?.to_string()),
        Kind::Unsigned(default) | Kind::Clamped(_, _, default) => {
            let n = unsigned(context)?;
            Some(if n > INT_MAX { default.to_string() } else { n.to_string() })
        }
        Kind::Positive(default) => {
            let n = unsigned(context)?;
            Some(if n == 0 || n > INT_MAX { default.to_string() } else { n.to_string() })
        }
        Kind::PositiveStrict(default) => {
            let n = unsigned(context)?;
            if n == 0 {
                return Err(index_size(&format!("Failed to set the '{member}' property on '{interface}': The value provided is 0, which is an invalid size."), context));
            }
            Some(if n > INT_MAX { default.to_string() } else { n.to_string() })
        }
        Kind::NonNegative => {
            let n = given.to_i32(context)?;
            if n < 0 {
                return Err(index_size(&format!("Failed to set the '{member}' property on '{interface}': The value provided ({n}) is negative."), context));
            }
            Some(n.to_string())
        }
        Kind::Const(_) | Kind::SelectType => return Ok(JsValue::undefined()),
    };
    write(id, name, value.as_deref(), context)
}

// ----- numbers and dates (HTML §4.10.5.1.7 to .13) -----

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (i64::from(month) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

const DAY_MS: f64 = 86_400_000.0;

/// The Monday of ISO week 1 of `year`, in days since the epoch.
fn week_one(year: i64) -> i64 {
    let fourth = days_from_civil(year, 1, 4);
    // 1970-01-01 was a Thursday: Monday is 0.
    fourth - (fourth + 3).rem_euclid(7)
}

fn time_ms(text: &str) -> Option<f64> {
    let (h, m, s, ms) = parse_time_string(text)?;
    Some(f64::from(h) * 3_600_000.0 + f64::from(m) * 60_000.0 + f64::from(s) * 1000.0 + f64::from(ms))
}

fn time_text(ms: f64) -> Option<String> {
    if !(0.0..DAY_MS).contains(&ms) {
        return None;
    }
    let total = ms.round() as u64;
    let (h, m, s, frac) = (total / 3_600_000, total / 60_000 % 60, total / 1000 % 60, total % 1000);
    Some(if frac != 0 {
        format!("{h:02}:{m:02}:{s:02}.{frac:03}")
    } else if s != 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}")
    })
}

fn steppable(ty: InputType) -> bool {
    matches!(ty, InputType::Date | InputType::Month | InputType::Week | InputType::Time | InputType::DatetimeLocal | InputType::Number | InputType::Range)
}

/// The type's "convert a string to a number".
fn to_number(ty: InputType, text: &str) -> Option<f64> {
    match ty {
        InputType::Number | InputType::Range => parse_float(text).filter(|n| n.is_finite()),
        InputType::Date => parse_date_string(text).map(|(y, m, d)| days_from_civil(i64::from(y), m, d) as f64 * DAY_MS),
        InputType::Month => parse_month_string(text).map(|(y, m)| (f64::from(y) - 1970.0) * 12.0 + f64::from(m) - 1.0),
        InputType::Week => parse_week_string(text).map(|(y, w)| (week_one(i64::from(y)) + (i64::from(w) - 1) * 7) as f64 * DAY_MS),
        InputType::Time => time_ms(text),
        InputType::DatetimeLocal => {
            let normalized = browser_dom::forms::normalize_local_datetime(text)?;
            let (date, time) = normalized.split_once('T')?;
            let (y, m, d) = parse_date_string(date)?;
            Some(days_from_civil(i64::from(y), m, d) as f64 * DAY_MS + time_ms(time)?)
        }
        _ => None,
    }
}

/// The type's "convert a number to a string".
fn from_number(ty: InputType, n: f64) -> Option<String> {
    if !n.is_finite() {
        return None;
    }
    let date = |days: i64| {
        let (y, m, d) = civil_from_days(days);
        (y >= 1).then(|| format!("{y:04}-{m:02}-{d:02}"))
    };
    match ty {
        InputType::Number | InputType::Range => Some(number_to_string(n)),
        InputType::Date => date((n / DAY_MS).floor() as i64),
        InputType::Month => {
            let months = n.floor() as i64;
            let (y, m) = (1970 + months.div_euclid(12), months.rem_euclid(12) + 1);
            (y >= 1).then(|| format!("{y:04}-{m:02}"))
        }
        InputType::Week => {
            let days = (n / DAY_MS).floor() as i64;
            let thursday = days - (days + 3).rem_euclid(7) + 3;
            let (year, ..) = civil_from_days(thursday);
            let week = (thursday - days_from_civil(year, 1, 1)) / 7 + 1;
            (year >= 1).then(|| format!("{year:04}-W{week:02}"))
        }
        InputType::Time => time_text(n),
        InputType::DatetimeLocal => {
            let days = (n / DAY_MS).floor();
            Some(format!("{}T{}", date(days as i64)?, time_text(n - days * DAY_MS)?))
        }
        _ => None,
    }
}

/// The allowed value step and the step base; `None` for `step=any`.
fn step_of(ty: InputType, step: Option<&str>, min: Option<&str>, default: Option<&str>) -> Option<(f64, f64)> {
    let (default_step, scale) = match ty {
        InputType::Date => (1.0, DAY_MS),
        InputType::Week => (1.0, 7.0 * DAY_MS),
        InputType::Time | InputType::DatetimeLocal => (60.0, 1000.0),
        _ => (1.0, 1.0),
    };
    let step = match step {
        Some(s) if s.eq_ignore_ascii_case("any") => return None,
        Some(s) => parse_float(s).filter(|v| *v > 0.0 && v.is_finite()).unwrap_or(default_step),
        None => default_step,
    };
    // Dates and months step by whole units.
    let step = if matches!(ty, InputType::Date | InputType::Month | InputType::Week) { step.round().max(1.0) } else { step };
    let base = min
        .and_then(|m| to_number(ty, m))
        .or_else(|| default.and_then(|d| to_number(ty, d)))
        .unwrap_or(if ty == InputType::Week { -259_200_000.0 } else { 0.0 });
    Some((step * scale, base))
}

fn aligned(value: f64, step: f64, base: f64) -> bool {
    let k = (value - base) / step;
    (k - k.round()).abs() <= 1e-9 * k.abs().max(1.0)
}

// ----- constraint validation (HTML §4.10.20) -----

#[derive(Debug, Default, Clone, Copy)]
struct Flags {
    value_missing: bool,
    type_mismatch: bool,
    pattern_mismatch: bool,
    too_long: bool,
    too_short: bool,
    range_underflow: bool,
    range_overflow: bool,
    step_mismatch: bool,
    bad_input: bool,
    custom_error: bool,
}

impl Flags {
    fn valid(&self) -> bool {
        !(self.value_missing
            || self.type_mismatch
            || self.pattern_mismatch
            || self.too_long
            || self.too_short
            || self.range_underflow
            || self.range_overflow
            || self.step_mismatch
            || self.bad_input
            || self.custom_error)
    }
}

/// Whether the element is a candidate for constraint validation.
fn will_validate(doc: &Document, id: NodeId) -> bool {
    let candidate = match html_local(doc, id) {
        Some("button") => doc.button_type(id) == "submit",
        Some("input") => {
            let ty = doc.input_type(id).unwrap_or(InputType::Text);
            let barred = matches!(ty, InputType::Hidden | InputType::Reset | InputType::Button);
            let read_only = ty.readonly_applies() && attr_of(doc, id, "readonly").is_some();
            !barred && !read_only
        }
        Some("select") => true,
        Some("textarea") => attr_of(doc, id, "readonly").is_none(),
        _ => false,
    };
    candidate && doc.disabled_state(id) != Some(true) && !doc.ancestors(id).any(|a| html_is(doc, a, "datalist"))
}

fn valid_email(text: &str) -> bool {
    let Some((local, domain)) = text.split_once('@') else { return false };
    let atext = |c: char| c.is_ascii_alphanumeric() || ".!#$%&'*+/=?^_`{|}~-".contains(c);
    let label = |l: &str| {
        (1..=63).contains(&l.len())
            && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && l.starts_with(|c: char| c.is_ascii_alphanumeric())
            && l.ends_with(|c: char| c.is_ascii_alphanumeric())
    };
    !local.is_empty() && local.chars().all(atext) && domain.split('.').all(label)
}

/// What the flags are computed from, read under one borrow.
struct Facts {
    local: String,
    ty: Option<InputType>,
    value: String,
    required: bool,
    mutable: bool,
    multiple: bool,
    pattern: Option<String>,
    max_length: Option<i64>,
    min_length: Option<i64>,
    min: Option<String>,
    max: Option<String>,
    step: Option<String>,
    default: Option<String>,
    checked: bool,
    group_checked: bool,
    group_required: bool,
    edited: bool,
    select_missing: bool,
}

fn facts(doc: &Document, id: NodeId) -> Option<Facts> {
    let local = html_local(doc, id)?.to_owned();
    let attr = |name: &str| attr_of(doc, id, name).map(str::to_owned);
    let length = |name: &str| integer(attr_of(doc, id, name)).filter(|n| (0..=INT_MAX).contains(n));
    let required = attr_of(doc, id, "required").is_some();
    let select_missing = local == "select" && required && {
        let options = doc.list_of_options(id);
        // The placeholder label option: the first option, a child of the
        // select, with an empty value, in a single-line select.
        let placeholder = (attr_of(doc, id, "multiple").is_none() && doc.display_size(id) == 1)
            .then(|| options.first().copied().filter(|&o| doc.parent(o) == Some(id) && doc.option_value(o).is_empty()))
            .flatten();
        !options.iter().any(|&o| doc.option_selectedness(o) && Some(o) != placeholder)
    };
    Some(Facts {
        ty: doc.input_type(id),
        value: doc.control_value(id),
        required,
        mutable: doc.control_is_mutable(id),
        multiple: attr_of(doc, id, "multiple").is_some(),
        pattern: attr("pattern"),
        max_length: length("maxlength"),
        min_length: length("minlength"),
        min: attr("min"),
        max: attr("max"),
        step: attr("step"),
        default: attr("value"),
        checked: doc.checkedness(id),
        group_checked: local == "input" && doc.radio_group(id).into_iter().chain([id]).any(|r| doc.checkedness(r)),
        group_required: local == "input" && doc.radio_group(id).into_iter().chain([id]).any(|r| attr_of(doc, r, "required").is_some()),
        edited: doc.value_edited_by_user(id),
        select_missing,
        local,
    })
}

/// Whether `value` matches the `pattern` attribute (HTML §4.10.5.3.6): the
/// whole value against the pattern compiled with the `v` flag; a pattern
/// that does not compile constrains nothing.
fn pattern_matches(pattern: &str, value: &str, context: &mut Context) -> bool {
    let Some(exec) = state(context).ok().and_then(|s| s.borrow().exec.clone()) else { return true };
    let constructor = context.intrinsics().constructors().regexp().constructor();
    let source = js_str(&format!("^(?:{pattern})$"));
    let compiled = ["v", "u"].into_iter().find_map(|flags| {
        // The pattern alone must compile too, so one that only parses
        // inside the group is not accepted.
        constructor.construct(&[js_str(pattern), js_str(flags)], None, context).ok()?;
        constructor.construct(&[source.clone(), js_str(flags)], None, context).ok()
    });
    let Some(regexp) = compiled else { return true };
    match exec.call(&regexp.into(), &[js_str(value)], context) {
        Ok(found) => !found.is_null(),
        Err(_) => true,
    }
}

fn flags(id: NodeId, context: &mut Context) -> JsResult<Flags> {
    // An element barred from constraint validation suffers from nothing.
    if !will_validate(&dom(context)?.borrow().doc, id) {
        return Ok(Flags::default());
    }
    let mut out = Flags { custom_error: state(context)?.borrow().custom.get(&id).is_some_and(|m| !m.is_empty()), ..Flags::default() };
    let Some(f) = facts(&dom(context)?.borrow().doc, id) else { return Ok(out) };
    let units = f.value.encode_utf16().count() as i64;
    match (f.local.as_str(), f.ty) {
        ("select", _) => out.value_missing = f.select_missing,
        ("textarea", _) => {
            out.value_missing = f.required && f.mutable && f.value.is_empty();
            out.too_long = f.edited && f.max_length.is_some_and(|m| units > m);
            out.too_short = f.edited && !f.value.is_empty() && f.min_length.is_some_and(|m| units < m);
        }
        ("input", Some(ty)) => {
            use InputType as I;
            let text_like = matches!(ty, I::Text | I::Search | I::Url | I::Tel | I::Email | I::Password);
            out.value_missing = match ty {
                I::Checkbox => f.required && !f.checked,
                // One required button makes its whole group required.
                I::Radio => f.group_required && !f.group_checked,
                I::File => f.required,
                _ if text_like || steppable(ty) && ty != I::Range => f.required && f.mutable && f.value.is_empty(),
                _ => false,
            };
            if !f.value.is_empty() {
                out.type_mismatch = match ty {
                    I::Url => url::Url::parse(&f.value).is_err(),
                    I::Email if f.multiple => !f.value.split(',').all(|a| valid_email(a.trim_matches(|c: char| c.is_ascii_whitespace()))),
                    I::Email => !valid_email(&f.value),
                    _ => false,
                };
                if text_like && let Some(pattern) = &f.pattern {
                    out.pattern_mismatch = if ty == I::Email && f.multiple {
                        !f.value.split(',').all(|part| pattern_matches(pattern, part, context))
                    } else {
                        !pattern_matches(pattern, &f.value, context)
                    };
                }
            }
            if text_like {
                out.too_long = f.edited && f.max_length.is_some_and(|m| units > m);
                out.too_short = f.edited && !f.value.is_empty() && f.min_length.is_some_and(|m| units < m);
            }
            if steppable(ty) && let Some(value) = to_number(ty, &f.value) {
                let min = f.min.as_deref().and_then(|m| to_number(ty, m));
                let max = f.max.as_deref().and_then(|m| to_number(ty, m));
                match (min, max) {
                    // A time's range may wrap around midnight.
                    (Some(min), Some(max)) if ty == I::Time && max < min => {
                        let outside = value > max && value < min;
                        out.range_underflow = outside;
                        out.range_overflow = outside;
                    }
                    _ => {
                        out.range_underflow = min.is_some_and(|m| value < m);
                        out.range_overflow = max.is_some_and(|m| value > m);
                    }
                }
                if let Some((step, base)) = step_of(ty, f.step.as_deref(), f.min.as_deref(), f.default.as_deref()) {
                    out.step_mismatch = !aligned(value, step, base);
                }
            }
        }
        _ => {}
    }
    Ok(out)
}

/// The message a browser shows for the control's first problem (Chrome's
/// wording), or the custom one.
fn validation_message(id: NodeId, context: &mut Context) -> JsResult<String> {
    if !will_validate(&dom(context)?.borrow().doc, id) {
        return Ok(String::new());
    }
    let found = flags(id, context)?;
    if found.valid() {
        return Ok(String::new());
    }
    if found.custom_error {
        return Ok(state(context)?.borrow().custom.get(&id).cloned().unwrap_or_default());
    }
    let shared = dom(context)?;
    let dom = shared.borrow();
    let Some(f) = facts(&dom.doc, id) else { return Ok(String::new()) };
    let units = f.value.encode_utf16().count();
    Ok(if found.value_missing {
        match (f.local.as_str(), f.ty) {
            ("select", _) => "Please select an item in the list.",
            (_, Some(InputType::Checkbox)) => "Please check this box if you want to proceed.",
            (_, Some(InputType::Radio)) => "Please select one of these options.",
            (_, Some(InputType::File)) => "Please select a file.",
            _ => "Please fill out this field.",
        }
        .to_owned()
    } else if found.type_mismatch {
        if f.ty == Some(InputType::Email) { "Please enter an email address." } else { "Please enter a URL." }.to_owned()
    } else if found.pattern_mismatch {
        "Please match the requested format.".to_owned()
    } else if found.too_long {
        format!("Please shorten this text to {} characters or less (you are currently using {units} characters).", f.max_length.unwrap_or(0))
    } else if found.too_short {
        format!("Please lengthen this text to {} characters or more (you are currently using {units} characters).", f.min_length.unwrap_or(0))
    } else if found.range_underflow {
        format!("Value must be greater than or equal to {}.", f.min.unwrap_or_default())
    } else if found.range_overflow {
        format!("Value must be less than or equal to {}.", f.max.unwrap_or_default())
    } else {
        // A step mismatch, or input the control cannot read.
        "Please enter a valid value.".to_owned()
    })
}

/// Fire `invalid` at each of `controls` that is a candidate and does not
/// satisfy its constraints. Returns those whose event was not cancelled,
/// and whether any was invalid.
fn fire_invalid(controls: &[NodeId], context: &mut Context) -> JsResult<(Vec<NodeId>, bool)> {
    let mut invalid = Vec::new();
    for &control in controls {
        let candidate = will_validate(&dom(context)?.borrow().doc, control);
        if candidate && !flags(control, context)?.valid() {
            invalid.push(control);
        }
    }
    let mut unhandled = Vec::new();
    for &control in &invalid {
        let event = crate::events::new_event("invalid", UiEventInit { cancelable: true, ..UiEventInit::default() }, context)?;
        if crate::events::dispatch(&event, EventTargetRef::Node(control), None, context)? {
            unhandled.push(control);
        }
    }
    Ok((unhandled, !invalid.is_empty()))
}

/// Validate `controls`; with `report`, the first whose `invalid` event
/// was not cancelled is focused, as a browser does before it shows the
/// message.
fn validate(controls: &[NodeId], report: bool, context: &mut Context) -> JsResult<bool> {
    let (unhandled, any) = fire_invalid(controls, context)?;
    if report && let Some(&first) = unhandled.first() {
        crate::focus::focus_node(first, context)?;
    }
    Ok(!any)
}

/// A form's submittable elements.
fn form_controls(form: NodeId, context: &mut Context) -> JsResult<Vec<NodeId>> {
    let shared = dom(context)?;
    let dom = shared.borrow();
    Ok(dom.doc.form_listed_elements(form).into_iter().filter(|&c| dom.doc.is_submittable(c)).collect())
}

/// HTML's "interactively validate the constraints" of a form, before it
/// is submitted.
pub(crate) fn validate_form(form: NodeId, context: &mut Context) -> JsResult<bool> {
    let controls = form_controls(form, context)?;
    validate(&controls, true, context)
}

#[derive(Debug, Trace, Finalize, JsData)]
struct ValidityData {
    #[unsafe_ignore_trace]
    id: NodeId,
}

fn validity_get(this: &JsValue, _: &[JsValue], index: &usize, context: &mut Context) -> JsResult<JsValue> {
    let id = this.as_object().and_then(|o| o.downcast_ref::<ValidityData>().map(|d| d.id)).ok_or_else(illegal_invocation)?;
    let f = flags(id, context)?;
    Ok([
        f.value_missing,
        f.type_mismatch,
        f.pattern_mismatch,
        f.too_long,
        f.too_short,
        f.range_underflow,
        f.range_overflow,
        f.step_mismatch,
        f.bad_input,
        f.custom_error,
        f.valid(),
    ][*index]
        .into())
}

const VALIDITY: [&str; 11] = [
    "valueMissing",
    "typeMismatch",
    "patternMismatch",
    "tooLong",
    "tooShort",
    "rangeUnderflow",
    "rangeOverflow",
    "stepMismatch",
    "badInput",
    "customError",
    "valid",
];

// ----- text selection (HTML §4.10.19) -----

fn selection_applies(doc: &Document, id: NodeId) -> bool {
    match html_local(doc, id) {
        Some("textarea") => true,
        Some("input") => matches!(doc.input_type(id), Some(InputType::Text | InputType::Search | InputType::Url | InputType::Tel | InputType::Password)),
        _ => false,
    }
}

fn units_of(text: &str, byte: usize) -> u32 {
    let byte = byte.min(text.len());
    let mut at = byte;
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    text[..at].encode_utf16().count() as u32
}

fn bytes_of(text: &str, units: u32) -> usize {
    let mut seen = 0;
    for (at, c) in text.char_indices() {
        if seen >= units {
            return at;
        }
        seen += c.len_utf16() as u32;
    }
    text.len()
}

/// The control's selection now: the tab's when it has not been read
/// since the task began, else what a script left, else collapsed at the
/// start.
fn selection(id: NodeId, context: &mut Context) -> JsResult<(u32, u32, Direction)> {
    let shared = state(context)?;
    let text = dom(context)?.borrow().doc.control_display_value(id);
    let length = text.encode_utf16().count() as u32;
    let mut state = shared.borrow_mut();
    if let Some((node, anchor, caret)) = state.tab_selection
        && node == id
    {
        state.tab_selection = None;
        let (a, c) = (units_of(&text, anchor), units_of(&text, caret));
        let range = (a.min(c), a.max(c));
        // A direction a script gave stays while the range is the same.
        let kept = state.selections.get(&id).filter(|s| (s.0, s.1) == range && s.2 == Direction::Forward).is_some();
        let direction = if c < a {
            Direction::Backward
        } else if kept {
            Direction::Forward
        } else {
            Direction::None
        };
        state.selections.insert(id, (range.0, range.1, direction));
    }
    let (start, end, direction) = state.selections.get(&id).copied().unwrap_or((0, 0, Direction::None));
    let end = end.min(length);
    Ok((start.min(end), end, direction))
}

/// Set the selection (clamped to the value), tell the tab, and fire
/// `select` as a task.
fn set_selection(id: NodeId, start: u32, end: u32, direction: Direction, context: &mut Context) -> JsResult<()> {
    let shared = state(context)?;
    let text = dom(context)?.borrow().doc.control_display_value(id);
    let length = text.encode_utf16().count() as u32;
    let end = end.min(length);
    let start = start.min(end);
    {
        let mut state = shared.borrow_mut();
        if state.tab_selection.is_some_and(|(node, ..)| node == id) {
            state.tab_selection = None;
        }
        state.selections.insert(id, (start, end, direction));
        state.selection_change = Some(TextSelection { node: id, start: bytes_of(&text, start), end: bytes_of(&text, end), backward: direction == Direction::Backward });
    }
    let fire = NativeJob::new(move |context| {
        let live = {
            let shared = dom(context)?;
            let dom = shared.borrow();
            dom.doc.contains(id) && dom.doc.is_connected(id)
        };
        if live && let Ok(event) = crate::events::new_event("select", UiEventInit { bubbles: true, ..UiEventInit::default() }, context) {
            let _ = crate::events::dispatch(&event, EventTargetRef::Node(id), None, context);
        }
        Ok(JsValue::undefined())
    });
    context.enqueue_job(Job::TimeoutJob(TimeoutJob::new(fire, 0)));
    Ok(())
}

/// A script set the control's value to something else: the cursor goes
/// to its end and nothing is selected.
pub(crate) fn value_set(id: NodeId, context: &mut Context) -> JsResult<()> {
    let (applies, text) = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        (selection_applies(&dom.doc, id), dom.doc.control_display_value(id))
    };
    if !applies {
        return Ok(());
    }
    let shared = state(context)?;
    let mut state = shared.borrow_mut();
    let length = text.encode_utf16().count() as u32;
    if state.tab_selection.is_some_and(|(node, ..)| node == id) {
        state.tab_selection = None;
    }
    state.selections.insert(id, (length, length, Direction::None));
    state.selection_change = Some(TextSelection { node: id, start: text.len(), end: text.len(), backward: false });
    Ok(())
}

fn direction_of(value: &JsValue, context: &mut Context) -> JsResult<Direction> {
    if value.is_undefined() {
        return Ok(Direction::None);
    }
    Ok(match value.to_string(context)?.to_std_string_escaped().as_str() {
        "forward" => Direction::Forward,
        "backward" => Direction::Backward,
        _ => Direction::None,
    })
}

fn not_selectable(interface: &str, member: &str, context: &mut Context) -> JsError {
    dom_exception(
        "InvalidStateError",
        &format!("Failed to execute '{member}' on '{interface}': The input element's type does not support selection."),
        context,
    )
}

// ----- the other native members -----

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    OptionLabel,
    OptionValue,
    OptionText,
    OptionIndex,
    OlStart,
    LabelControl,
    LabelForm,
    OwnerForm,
    LegendForm,
    Collection(Special),
    /// `labels`: null for a hidden input.
    Labels,
    RowIndex,
    SectionRowIndex,
    CellIndex,
    TextAreaDefault,
    TextLength,
    WillValidate,
    Validity,
    ValidationMessage,
    CheckValidity,
    ReportValidity,
    SetCustomValidity,
    FormCheck,
    FormReport,
    ValueAsNumber,
    ValueAsDate,
    StepUp,
    StepDown,
    List,
    ShowPicker,
    Select,
    SelectionStart,
    SelectionEnd,
    SelectionDirection,
    SetSelectionRange,
    SetRangeText,
    /// An element-reflecting member over this content attribute.
    Ref(&'static str),
    /// `input.width` / `height`.
    InputSize(bool),
    ReturnValue,
}

struct Spec {
    interface: &'static str,
    name: &'static str,
    op: Op,
    /// An accessor with a setter.
    settable: bool,
    /// A method, with its length.
    method: Option<usize>,
}

fn accessor(interface: &'static str, name: &'static str, op: Op, settable: bool) -> Spec {
    Spec { interface, name, op, settable, method: None }
}

fn method(interface: &'static str, name: &'static str, op: Op, length: usize) -> Spec {
    Spec { interface, name, op, settable: false, method: Some(length) }
}

static SPECS: LazyLock<Vec<Spec>> = LazyLock::new(|| {
    let mut specs = vec![
        accessor("HTMLOptionElement", "label", Op::OptionLabel, true),
        accessor("HTMLOptionElement", "value", Op::OptionValue, true),
        accessor("HTMLOptionElement", "text", Op::OptionText, true),
        accessor("HTMLOptionElement", "index", Op::OptionIndex, false),
        accessor("HTMLOListElement", "start", Op::OlStart, true),
        accessor("HTMLLabelElement", "control", Op::LabelControl, false),
        accessor("HTMLLabelElement", "form", Op::LabelForm, false),
        accessor("HTMLFieldSetElement", "form", Op::OwnerForm, false),
        accessor("HTMLOutputElement", "form", Op::OwnerForm, false),
        accessor("HTMLObjectElement", "form", Op::OwnerForm, false),
        accessor("HTMLLegendElement", "form", Op::LegendForm, false),
        accessor("HTMLTableElement", "rows", Op::Collection(Special::TableRows), false),
        accessor("HTMLTableElement", "tBodies", Op::Collection(Special::TBodies), false),
        accessor("HTMLTableSectionElement", "rows", Op::Collection(Special::SectionRows), false),
        accessor("HTMLTableRowElement", "cells", Op::Collection(Special::RowCells), false),
        accessor("HTMLMapElement", "areas", Op::Collection(Special::MapAreas), false),
        accessor("HTMLSelectElement", "selectedOptions", Op::Collection(Special::SelectedOptions), false),
        accessor("HTMLFieldSetElement", "elements", Op::Collection(Special::FieldsetElements), false),
        accessor("HTMLDataListElement", "options", Op::Collection(Special::DatalistOptions), false),
        accessor("HTMLTableRowElement", "rowIndex", Op::RowIndex, false),
        accessor("HTMLTableRowElement", "sectionRowIndex", Op::SectionRowIndex, false),
        accessor("HTMLTableCellElement", "cellIndex", Op::CellIndex, false),
        accessor("HTMLTextAreaElement", "defaultValue", Op::TextAreaDefault, true),
        accessor("HTMLTextAreaElement", "textLength", Op::TextLength, false),
        method("HTMLFormElement", "checkValidity", Op::FormCheck, 0),
        method("HTMLFormElement", "reportValidity", Op::FormReport, 0),
        accessor("HTMLInputElement", "valueAsNumber", Op::ValueAsNumber, true),
        accessor("HTMLInputElement", "valueAsDate", Op::ValueAsDate, true),
        method("HTMLInputElement", "stepUp", Op::StepUp, 0),
        method("HTMLInputElement", "stepDown", Op::StepDown, 0),
        accessor("HTMLInputElement", "list", Op::List, false),
        method("HTMLInputElement", "showPicker", Op::ShowPicker, 0),
        method("HTMLSelectElement", "showPicker", Op::ShowPicker, 0),
        accessor("HTMLInputElement", "width", Op::InputSize(true), true),
        accessor("HTMLInputElement", "height", Op::InputSize(false), true),
        accessor("HTMLInputElement", "popoverTargetElement", Op::Ref("popovertarget"), true),
        accessor("HTMLButtonElement", "popoverTargetElement", Op::Ref("popovertarget"), true),
        accessor("HTMLButtonElement", "commandForElement", Op::Ref("commandfor"), true),
        accessor("HTMLDialogElement", "returnValue", Op::ReturnValue, true),
    ];
    for interface in ["HTMLInputElement", "HTMLTextAreaElement"] {
        specs.extend([
            method(interface, "select", Op::Select, 0),
            accessor(interface, "selectionStart", Op::SelectionStart, true),
            accessor(interface, "selectionEnd", Op::SelectionEnd, true),
            accessor(interface, "selectionDirection", Op::SelectionDirection, true),
            method(interface, "setSelectionRange", Op::SetSelectionRange, 2),
            method(interface, "setRangeText", Op::SetRangeText, 1),
        ]);
    }
    for interface in ["HTMLButtonElement", "HTMLInputElement", "HTMLSelectElement", "HTMLTextAreaElement", "HTMLFieldSetElement", "HTMLOutputElement", "HTMLObjectElement"] {
        specs.extend([
            accessor(interface, "willValidate", Op::WillValidate, false),
            accessor(interface, "validity", Op::Validity, false),
            accessor(interface, "validationMessage", Op::ValidationMessage, false),
            method(interface, "checkValidity", Op::CheckValidity, 0),
            method(interface, "reportValidity", Op::ReportValidity, 0),
            method(interface, "setCustomValidity", Op::SetCustomValidity, 1),
        ]);
    }
    for interface in ["HTMLButtonElement", "HTMLInputElement", "HTMLMeterElement", "HTMLOutputElement", "HTMLProgressElement", "HTMLSelectElement", "HTMLTextAreaElement"] {
        specs.push(accessor(interface, "labels", Op::Labels, false));
    }
    specs
});

fn wrap_opt(id: Option<NodeId>, context: &mut Context) -> JsResult<JsValue> {
    match id {
        Some(id) => wrap(id, context),
        None => Ok(JsValue::null()),
    }
}

fn invalid_state(what: &str, context: &mut Context) -> JsError {
    dom_exception("InvalidStateError", what, context)
}

/// Set an input's value from a number, as `valueAsNumber` and the
/// stepping methods do.
fn set_number(id: NodeId, ty: InputType, n: f64, context: &mut Context) -> JsResult<()> {
    let text = from_number(ty, n).unwrap_or_default();
    let _ = dom(context)?.borrow_mut().doc.set_value_by_script(id, &text);
    dom(context)?.borrow_mut().note_controls_changed();
    Ok(())
}

fn step(id: NodeId, args: &[JsValue], up: bool, context: &mut Context) -> JsResult<JsValue> {
    let member = if up { "stepUp" } else { "stepDown" };
    let n = match args.first().filter(|a| !a.is_undefined()) {
        Some(n) => n.to_i32(context)?,
        None => 1,
    };
    let (ty, value, min, max, step_attr, default) = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        let attr = |name: &str| attr_of(&dom.doc, id, name).map(str::to_owned);
        (dom.doc.input_type(id).unwrap_or(InputType::Text), dom.doc.control_value(id), attr("min"), attr("max"), attr("step"), attr("value"))
    };
    let failed = |context: &mut Context| invalid_state(&format!("Failed to execute '{member}' on 'HTMLInputElement': This form element is not steppable."), context);
    if !steppable(ty) {
        return Err(failed(context));
    }
    let Some((step, base)) = step_of(ty, step_attr.as_deref(), min.as_deref(), default.as_deref()) else {
        return Err(failed(context));
    };
    // A range has a default minimum and maximum.
    let range = ty == InputType::Range;
    let min = min.as_deref().and_then(|m| to_number(ty, m)).or(range.then_some(0.0));
    let max = max.as_deref().and_then(|m| to_number(ty, m)).or(range.then_some(100.0));
    if let (Some(min), Some(max)) = (min, max) {
        if min > max {
            return Ok(JsValue::undefined());
        }
        // No value in the range is on a step.
        let first = base + ((min - base) / step).ceil() * step;
        if first > max + step * 1e-9 {
            return Ok(JsValue::undefined());
        }
    }
    let before = to_number(ty, &value).unwrap_or(0.0);
    let mut now = before;
    if !aligned(now, step, base) {
        let k = (now - base) / step;
        now = base + if up { k.ceil() } else { k.floor() } * step;
    } else {
        let delta = f64::from(n) * step;
        now += if up { delta } else { -delta };
    }
    if let Some(min) = min
        && now < min
    {
        now = base + ((min - base) / step).ceil() * step;
    }
    if let Some(max) = max
        && now > max
    {
        now = base + ((max - base) / step).floor() * step;
    }
    if (up && now < before) || (!up && now > before) {
        return Ok(JsValue::undefined());
    }
    set_number(id, ty, now, context)?;
    Ok(JsValue::undefined())
}

fn special(this: &JsValue, args: &[JsValue], at: &(usize, bool), context: &mut Context) -> JsResult<JsValue> {
    let spec = &SPECS[at.0];
    let setting = at.1;
    let id = element_of(this, spec.interface, context)?;
    let given = args.get_or_undefined(0).clone();
    let text = |context: &mut Context| -> JsResult<String> { Ok(given.to_string(context)?.to_std_string_escaped()) };
    let what = format!("'{}' on '{}'", spec.name, spec.interface);
    match spec.op {
        Op::OptionLabel | Op::OptionValue if setting => {
            let value = text(context)?;
            write(id, if spec.op == Op::OptionLabel { "label" } else { "value" }, Some(&value), context)
        }
        Op::OptionLabel => Ok(js_str(&dom(context)?.borrow().doc.option_label(id))),
        Op::OptionValue => Ok(js_str(&dom(context)?.borrow().doc.option_value(id))),
        Op::OptionText | Op::TextAreaDefault if setting => {
            let value = text(context)?;
            crate::custom::with_reactions(context, |context| {
                let shared = dom(context)?;
                string_replace_all(&mut shared.borrow_mut(), id, &value);
                flush_images(context);
                crate::observers::drain(context);
                Ok(JsValue::undefined())
            })
        }
        Op::OptionText => Ok(js_str(&dom(context)?.borrow().doc.option_text(id))),
        Op::TextAreaDefault => Ok(js_str(&dom(context)?.borrow().doc.text_content(id))),
        Op::OptionIndex => {
            let shared = dom(context)?;
            let dom = shared.borrow();
            let select = dom.doc.ancestors(id).find(|&a| html_is(&dom.doc, a, "select"));
            let index = select.and_then(|s| dom.doc.list_of_options(s).iter().position(|&o| o == id)).unwrap_or(0);
            Ok((index as f64).into())
        }
        Op::OlStart if setting => {
            let value = given.to_i32(context)?.to_string();
            write(id, "start", Some(&value), context)
        }
        Op::OlStart => {
            let shared = dom(context)?;
            let dom = shared.borrow();
            let doc = &dom.doc;
            let start = integer(attr_of(doc, id, "start")).and_then(|n| i32::try_from(n).ok()).unwrap_or_else(|| {
                if attr_of(doc, id, "reversed").is_some() { doc.children(id).filter(|&c| html_is(doc, c, "li")).count() as i32 } else { 1 }
            });
            Ok(start.into())
        }
        Op::LabelControl => {
            let control = labeled_control(&dom(context)?.borrow().doc, id);
            wrap_opt(control, context)
        }
        Op::LabelForm => {
            let form = {
                let shared = dom(context)?;
                let dom = shared.borrow();
                labeled_control(&dom.doc, id).and_then(|c| dom.doc.form_owner(c))
            };
            wrap_opt(form, context)
        }
        Op::OwnerForm => {
            let form = dom(context)?.borrow().doc.form_owner(id);
            wrap_opt(form, context)
        }
        Op::LegendForm => {
            let form = {
                let shared = dom(context)?;
                let dom = shared.borrow();
                dom.doc.parent(id).filter(|&p| html_is(&dom.doc, p, "fieldset")).and_then(|p| dom.doc.form_owner(p))
            };
            wrap_opt(form, context)
        }
        Op::Collection(which) => collection(id, which, context),
        Op::Labels => {
            if dom(context)?.borrow().doc.input_type(id) == Some(InputType::Hidden) {
                return Ok(JsValue::null());
            }
            collection(id, Special::Labels, context)
        }
        Op::RowIndex | Op::SectionRowIndex | Op::CellIndex => {
            let shared = dom(context)?;
            let dom = shared.borrow();
            let doc = &dom.doc;
            let parent = doc.parent(id);
            let section = |p: NodeId| matches!(html_local(doc, p), Some("thead" | "tbody" | "tfoot"));
            let found = match spec.op {
                Op::RowIndex => {
                    let table = parent.and_then(|p| if html_is(doc, p, "table") { Some(p) } else if section(p) { doc.parent(p).filter(|&t| html_is(doc, t, "table")) } else { None });
                    table.and_then(|t| special_members(doc, t, Special::TableRows).iter().position(|&r| r == id))
                }
                Op::SectionRowIndex => parent
                    .filter(|&p| html_is(doc, p, "table") || section(p))
                    .and_then(|p| special_members(doc, p, Special::SectionRows).iter().position(|&r| r == id)),
                _ => parent.filter(|&p| html_is(doc, p, "tr")).and_then(|p| special_members(doc, p, Special::RowCells).iter().position(|&c| c == id)),
            };
            Ok(found.map_or(-1.0, |i| i as f64).into())
        }
        Op::TextLength => Ok((dom(context)?.borrow().doc.control_value(id).encode_utf16().count() as f64).into()),
        Op::WillValidate => Ok(will_validate(&dom(context)?.borrow().doc, id).into()),
        Op::Validity => {
            let shared = state(context)?;
            if let Some(o) = shared.borrow().validity.get(&id) {
                return Ok(o.clone().into());
            }
            let Some((proto, _)) = interface_pair("ValidityState", context)? else { return Ok(JsValue::undefined()) };
            let object = JsObject::from_proto_and_data(proto, ValidityData { id });
            shared.borrow_mut().validity.insert(id, object.clone());
            Ok(object.into())
        }
        Op::ValidationMessage => Ok(js_str(&validation_message(id, context)?)),
        Op::CheckValidity => Ok(validate(&[id], false, context)?.into()),
        Op::ReportValidity => Ok(validate(&[id], true, context)?.into()),
        Op::SetCustomValidity => {
            if args.is_empty() {
                return Err(type_error(format!("Failed to execute {what}: 1 argument required, but only 0 present.")));
            }
            let message = text(context)?;
            state(context)?.borrow_mut().custom.insert(id, message);
            Ok(JsValue::undefined())
        }
        Op::FormCheck | Op::FormReport => {
            let controls = form_controls(id, context)?;
            Ok(validate(&controls, spec.op == Op::FormReport, context)?.into())
        }
        Op::ValueAsNumber | Op::ValueAsDate => {
            let (ty, value) = {
                let shared = dom(context)?;
                let dom = shared.borrow();
                (dom.doc.input_type(id).unwrap_or(InputType::Text), dom.doc.control_value(id))
            };
            let dated = matches!(ty, InputType::Date | InputType::Month | InputType::Week | InputType::Time);
            let applies = if spec.op == Op::ValueAsDate { dated } else { steppable(ty) };
            if !setting {
                let number = if applies { to_number(ty, &value) } else { None };
                if spec.op == Op::ValueAsNumber {
                    return Ok(number.unwrap_or(f64::NAN).into());
                }
                // A month as a date: the first of the month.
                let ms = match (ty, number) {
                    (InputType::Month, Some(months)) => {
                        let months = months as i64;
                        Some(days_from_civil(1970 + months.div_euclid(12), months.rem_euclid(12) as u32 + 1, 1) as f64 * DAY_MS)
                    }
                    (_, n) => n,
                };
                return match ms {
                    Some(ms) => Ok(context.intrinsics().constructors().date().constructor().construct(&[ms.into()], None, context)?.into()),
                    None => Ok(JsValue::null()),
                };
            }
            if !applies {
                return Err(invalid_state(&format!("Failed to set the '{}' property on 'HTMLInputElement': This input element does not support this.", spec.name), context));
            }
            let number = if spec.op == Op::ValueAsNumber {
                let n = given.to_number(context)?;
                if n.is_infinite() {
                    return Err(type_error("Failed to set the 'valueAsNumber' property on 'HTMLInputElement': The provided double value is non-finite."));
                }
                n
            } else if given.is_null() {
                f64::NAN
            } else {
                let get_time = state(context)?.borrow().get_time.clone();
                let ms = match (get_time, given.is_object()) {
                    (Some(get_time), true) => get_time.call(&given, &[], context).ok().and_then(|v| v.as_number()),
                    _ => None,
                };
                let Some(ms) = ms else {
                    return Err(type_error("Failed to set the 'valueAsDate' property on 'HTMLInputElement': The provided value is not a Date."));
                };
                if ty == InputType::Month && ms.is_finite() {
                    let (y, m, _) = civil_from_days((ms / DAY_MS).floor() as i64);
                    ((y - 1970) * 12 + i64::from(m) - 1) as f64
                } else {
                    ms
                }
            };
            set_number(id, ty, number, context)?;
            Ok(JsValue::undefined())
        }
        Op::StepUp => step(id, args, true, context),
        Op::StepDown => step(id, args, false, context),
        Op::List => {
            let list = {
                let shared = dom(context)?;
                let dom = shared.borrow();
                attr_of(&dom.doc, id, "list").and_then(|l| by_id(&dom.doc, id, l)).filter(|&l| html_is(&dom.doc, l, "datalist"))
            };
            wrap_opt(list, context)
        }
        Op::ShowPicker => {
            if !dom(context)?.borrow().doc.control_is_mutable(id) {
                return Err(invalid_state(&format!("Failed to execute {what}: The element is not mutable."), context));
            }
            Err(dom_exception("NotAllowedError", &format!("Failed to execute {what}: A user gesture is required."), context))
        }
        Op::InputSize(width) if setting => {
            let n = i64::from(given.to_u32(context)?);
            let value = if n > INT_MAX { "0".to_owned() } else { n.to_string() };
            write(id, if width { "width" } else { "height" }, Some(&value), context)
        }
        Op::InputSize(width) => {
            if dom(context)?.borrow().doc.input_type(id) != Some(InputType::Image) {
                return Ok(0.into());
            }
            Ok(match crate::view::rendered_boxes(id, context)? {
                Some((_, content)) => f64::from(if width { content.width } else { content.height }.round()).into(),
                None => 0.into(),
            })
        }
        Op::Ref(name) if setting => {
            if given.is_null_or_undefined() {
                state(context)?.borrow_mut().explicit.remove(&(id, name));
                return write(id, name, None, context);
            }
            let target = node_id_of(&given, context)?.filter(|&t| dom(context).is_ok_and(|d| d.borrow().doc.element(t).is_some()));
            let Some(target) = target else {
                return Err(type_error(format!("Failed to set the '{}' property on '{}': Failed to convert value to 'Element'.", spec.name, spec.interface)));
            };
            state(context)?.borrow_mut().explicit.insert((id, name), target);
            write(id, name, Some(""), context)
        }
        Op::Ref(name) => {
            let explicit = state(context)?.borrow().explicit.get(&(id, name)).copied();
            let found = {
                let shared = dom(context)?;
                let dom = shared.borrow();
                let doc = &dom.doc;
                match attr_of(doc, id, name) {
                    None => None,
                    Some(value) => explicit
                        .filter(|&e| doc.contains(e) && root_of(doc, e) == root_of(doc, id))
                        .or_else(|| if explicit.is_some() { None } else { by_id(doc, id, value) }),
                }
            };
            wrap_opt(found, context)
        }
        Op::ReturnValue if setting => {
            let value = text(context)?;
            state(context)?.borrow_mut().return_values.insert(id, value);
            Ok(JsValue::undefined())
        }
        Op::ReturnValue => Ok(js_str(state(context)?.borrow().return_values.get(&id).map_or("", String::as_str))),
        Op::Select | Op::SelectionStart | Op::SelectionEnd | Op::SelectionDirection | Op::SetSelectionRange | Op::SetRangeText => {
            let applies = selection_applies(&dom(context)?.borrow().doc, id);
            if spec.op == Op::Select {
                // Every text entry type has selectable text here but the
                // ones with no text at all.
                let has_text = applies
                    || matches!(
                        dom(context)?.borrow().doc.input_type(id),
                        Some(InputType::Email | InputType::Number | InputType::Date | InputType::Month | InputType::Week | InputType::Time | InputType::DatetimeLocal)
                    );
                if has_text {
                    set_selection(id, 0, u32::MAX, Direction::None, context)?;
                }
                return Ok(JsValue::undefined());
            }
            if !applies {
                if !setting && spec.method.is_none() {
                    return Ok(JsValue::null());
                }
                return Err(not_selectable(spec.interface, spec.name, context));
            }
            let (start, end, direction) = selection(id, context)?;
            match spec.op {
                Op::SelectionStart if setting => {
                    let value = if given.is_null() { 0 } else { given.to_u32(context)? };
                    set_selection(id, value, end.max(value), direction, context)?;
                }
                Op::SelectionEnd if setting => {
                    let value = if given.is_null() { 0 } else { given.to_u32(context)? };
                    set_selection(id, start, value, direction, context)?;
                }
                Op::SelectionDirection if setting => {
                    let direction = if given.is_null() { Direction::None } else { direction_of(&given, context)? };
                    set_selection(id, start, end, direction, context)?;
                }
                Op::SelectionStart => return Ok(start.into()),
                Op::SelectionEnd => return Ok(end.into()),
                Op::SelectionDirection => {
                    return Ok(js_str(match direction {
                        Direction::None => "none",
                        Direction::Forward => "forward",
                        Direction::Backward => "backward",
                    }));
                }
                Op::SetSelectionRange => {
                    if args.len() < 2 {
                        return Err(type_error(format!("Failed to execute {what}: 2 arguments required, but only {} present.", args.len())));
                    }
                    let number = |v: &JsValue, context: &mut Context| -> JsResult<u32> { if v.is_null() { Ok(0) } else { v.to_u32(context) } };
                    let (s, e) = (number(&args[0], context)?, number(&args[1], context)?);
                    let direction = direction_of(args.get_or_undefined(2), context)?;
                    set_selection(id, s, e, direction, context)?;
                }
                _ => {
                    // setRangeText(replacement, start, end, selectMode).
                    if args.is_empty() {
                        return Err(type_error(format!("Failed to execute {what}: 1 argument required, but only 0 present.")));
                    }
                    let replacement: Vec<u16> = given.to_string(context)?.to_vec();
                    let (mut from, mut to) = (start, end);
                    if args.len() > 1 {
                        from = args[1].to_u32(context)?;
                        to = args.get_or_undefined(2).to_u32(context)?;
                        if from > to {
                            return Err(index_size(&format!("Failed to execute {what}: The provided start value ({from}) is larger than the provided end value ({to})."), context));
                        }
                    }
                    let mode = match args.get(3).filter(|m| !m.is_undefined()) {
                        None => "preserve".to_owned(),
                        Some(m) => m.to_string(context)?.to_std_string_escaped(),
                    };
                    if !matches!(mode.as_str(), "select" | "start" | "end" | "preserve") {
                        return Err(type_error(format!("Failed to execute {what}: The provided value '{mode}' is not a valid enum value of type SelectionMode.")));
                    }
                    let mut value: Vec<u16> = dom(context)?.borrow().doc.control_display_value(id).encode_utf16().collect();
                    let length = value.len() as u32;
                    let (from, to) = (from.min(length), to.min(length));
                    value.splice(from as usize..to as usize, replacement.iter().copied());
                    let new_end = from + replacement.len() as u32;
                    {
                        let shared = dom(context)?;
                        let mut dom = shared.borrow_mut();
                        dom.doc.set_raw_value(id, &String::from_utf16_lossy(&value));
                        dom.note_controls_changed();
                    }
                    let (mut s, mut e) = (start, end);
                    match mode.as_str() {
                        "select" => (s, e) = (from, new_end),
                        "start" => (s, e) = (from, from),
                        "end" => (s, e) = (new_end, new_end),
                        _ => {
                            let delta = i64::from(new_end) - i64::from(to);
                            let shift = |p: u32, edge: u32| -> u32 {
                                if p > to {
                                    (i64::from(p) + delta).max(0) as u32
                                } else if p > from {
                                    edge
                                } else {
                                    p
                                }
                            };
                            (s, e) = (shift(s, from), shift(e, new_end));
                        }
                    }
                    set_selection(id, s, e, direction, context)?;
                }
            }
            Ok(JsValue::undefined())
        }
    }
}

// ----- the members written in script -----

/// The tree-editing members, over the DOM's own operations: each entry is
/// `[interface, member, getter, setter, method, length]`, installed as
/// native functions.
const SCRIPTED: &str = r#"(function (document, fire, ownerOf, DataTransfer, DOMException, setTimeout) {
    const TE = TypeError, apply = Reflect.apply, describe = Object.getOwnPropertyDescriptor;
    const E = Element.prototype, N = Node.prototype;
    const get = function (proto, name) { return describe(proto, name).get; };
    const localNameOf = get(E, 'localName'), namespaceOf = get(E, 'namespaceURI'), childrenOf = get(E, 'children');
    const getAttribute = E.getAttribute, setAttribute = E.setAttribute, removeAttribute = E.removeAttribute, hasAttribute = E.hasAttribute;
    const removeSelf = E.remove;
    const parentOf = get(N, 'parentNode'), firstChildOf = get(N, 'firstChild'), connectedOf = get(N, 'isConnected');
    const textOf = get(N, 'textContent'), setText = describe(N, 'textContent').set;
    const insertBefore = N.insertBefore, appendChild = N.appendChild, removeChild = N.removeChild, contains = N.contains;
    const createElement = Document.prototype.createElement;
    const WM = WeakMap, wmGet = WM.prototype.get, wmSet = WM.prototype.set, wmHas = WM.prototype.has, wmDelete = WM.prototype.delete;
    const HTML = 'http://www.w3.org/1999/xhtml';
    const out = [];
    function accessor(iface, name, getter, setter) { out[out.length] = [iface, name, getter, setter === undefined ? null : setter, null, 0]; }
    function method(iface, name, length, f) { out[out.length] = [iface, name, null, null, f, length]; }
    function isObject(v) { return v !== null && (typeof v === 'object' || typeof v === 'function'); }
    function localOf(o) {
        if (!isObject(o)) return null;
        try { return apply(namespaceOf, o, []) === HTML ? apply(localNameOf, o, []) : null; } catch (e) { return null; }
    }
    function is(o) {
        const n = localOf(o);
        for (let i = 1; i < arguments.length; i++) if (arguments[i] === n) return true;
        return false;
    }
    function el(o) {
        const n = localOf(o);
        for (let i = 1; i < arguments.length; i++) if (arguments[i] === n) return o;
        throw new TE('Illegal invocation');
    }
    function need(n, given, what) {
        if (given < n) throw new TE("Failed to execute " + what + ": " + n + " argument" + (n > 1 ? 's' : '') + " required, but only " + given + " present.");
    }
    function kids(e) {
        const all = apply(childrenOf, e, []), found = [];
        for (let i = 0; i < all.length; i++) {
            const n = localOf(all[i]);
            for (let j = 1; j < arguments.length; j++) if (arguments[j] === n) { found[found.length] = all[i]; break; }
        }
        return found;
    }
    function make(name) { return apply(createElement, document, [name]); }
    function drop(node) { const p = apply(parentOf, node, []); if (p !== null) apply(removeChild, p, [node]); }
    function indexError(what, index, count) {
        return new DOMException("Failed to execute " + what + ": The index provided (" + index + ") is " + (index < -1 ? 'less than -1.' : 'greater than the number of items (' + count + ').'), 'IndexSizeError');
    }

    // ----- tables -----
    const T = 'HTMLTableElement', S = 'HTMLTableSectionElement', R = 'HTMLTableRowElement';
    const tableRows = get(HTMLTableElement.prototype, 'rows'), sectionRows = get(HTMLTableSectionElement.prototype, 'rows');
    const rowCells = get(HTMLTableRowElement.prototype, 'cells');
    function afterHeader(table) {
        const all = apply(childrenOf, table, []);
        for (let i = 0; i < all.length; i++) if (!is(all[i], 'caption', 'colgroup')) return all[i];
        return null;
    }
    function part(table, name) { const found = kids(table, name); return found.length ? found[0] : null; }
    function setPart(table, name, what, value, place) {
        if (value !== null && value !== undefined) {
            if (!is(value, 'caption', 'thead', 'tbody', 'tfoot')) throw new TE("Failed to set the '" + what + "' property on 'HTMLTableElement': Failed to convert value to '" + (name === 'caption' ? 'HTMLTableCaptionElement' : 'HTMLTableSectionElement') + "'.");
            if (!is(value, name)) throw new DOMException("Failed to set the '" + what + "' property on 'HTMLTableElement': Not a " + name + " element.", 'HierarchyRequestError');
        }
        const old = part(table, name);
        if (old !== null) drop(old);
        if (value !== null && value !== undefined) place(table, value);
    }
    function placeCaption(table, v) { apply(insertBefore, table, [v, apply(firstChildOf, table, [])]); }
    function placeHead(table, v) { apply(insertBefore, table, [v, afterHeader(table)]); }
    function placeFoot(table, v) { apply(appendChild, table, [v]); }
    function ensure(table, name, place) {
        let found = part(table, name);
        if (found === null) { found = make(name); place(table, found); }
        return found;
    }
    accessor(T, 'caption', function () { return part(el(this, 'table'), 'caption'); }, function (v) { setPart(el(this, 'table'), 'caption', 'caption', v, placeCaption); });
    accessor(T, 'tHead', function () { return part(el(this, 'table'), 'thead'); }, function (v) { setPart(el(this, 'table'), 'thead', 'tHead', v, placeHead); });
    accessor(T, 'tFoot', function () { return part(el(this, 'table'), 'tfoot'); }, function (v) { setPart(el(this, 'table'), 'tfoot', 'tFoot', v, placeFoot); });
    method(T, 'createCaption', 0, function () { return ensure(el(this, 'table'), 'caption', placeCaption); });
    method(T, 'deleteCaption', 0, function () { const c = part(el(this, 'table'), 'caption'); if (c !== null) drop(c); });
    method(T, 'createTHead', 0, function () { return ensure(el(this, 'table'), 'thead', placeHead); });
    method(T, 'deleteTHead', 0, function () { const c = part(el(this, 'table'), 'thead'); if (c !== null) drop(c); });
    method(T, 'createTFoot', 0, function () { return ensure(el(this, 'table'), 'tfoot', placeFoot); });
    method(T, 'deleteTFoot', 0, function () { const c = part(el(this, 'table'), 'tfoot'); if (c !== null) drop(c); });
    method(T, 'createTBody', 0, function () {
        const table = el(this, 'table'), bodies = kids(table, 'tbody'), body = make('tbody');
        if (bodies.length) {
            const last = bodies[bodies.length - 1], all = apply(childrenOf, table, []);
            let next = null;
            for (let i = 0; i < all.length - 1; i++) if (all[i] === last) next = all[i + 1];
            apply(insertBefore, table, [body, next]);
        } else {
            apply(appendChild, table, [body]);
        }
        return body;
    });
    function insertInto(owner, rows, index, what, fallback) {
        index = index === undefined ? -1 : index | 0;
        const count = rows.length;
        if (index < -1 || index > count) throw indexError(what, index, count);
        const row = make('tr');
        if (index === -1 || index === count) fallback(row); else apply(insertBefore, apply(parentOf, rows[index], []), [row, rows[index]]);
        return row;
    }
    function deleteFrom(rows, index, what, given) {
        need(1, given, what);
        index = index | 0;
        const count = rows.length;
        if (index < -1 || index >= count) {
            if (index === -1 && count === 0) return;
            throw indexError(what, index, count);
        }
        drop(rows[index === -1 ? count - 1 : index]);
    }
    method(T, 'insertRow', 0, function (index) {
        const table = el(this, 'table'), rows = apply(tableRows, table, []);
        return insertInto(table, rows, index, "'insertRow' on 'HTMLTableElement'", function (row) {
            if (rows.length) { apply(appendChild, apply(parentOf, rows[rows.length - 1], []), [row]); return; }
            const bodies = kids(table, 'tbody');
            let body;
            if (bodies.length) body = bodies[bodies.length - 1]; else { body = make('tbody'); apply(appendChild, table, [body]); }
            apply(appendChild, body, [row]);
        });
    });
    method(T, 'deleteRow', 1, function (index) { deleteFrom(apply(tableRows, el(this, 'table'), []), index, "'deleteRow' on 'HTMLTableElement'", arguments.length); });
    method(S, 'insertRow', 0, function (index) {
        const section = el(this, 'thead', 'tbody', 'tfoot');
        return insertInto(section, apply(sectionRows, section, []), index, "'insertRow' on 'HTMLTableSectionElement'", function (row) { apply(appendChild, section, [row]); });
    });
    method(S, 'deleteRow', 1, function (index) { deleteFrom(apply(sectionRows, el(this, 'thead', 'tbody', 'tfoot'), []), index, "'deleteRow' on 'HTMLTableSectionElement'", arguments.length); });
    method(R, 'insertCell', 0, function (index) {
        const row = el(this, 'tr'), cells = apply(rowCells, row, []);
        index = index === undefined ? -1 : index | 0;
        if (index < -1 || index > cells.length) throw indexError("'insertCell' on 'HTMLTableRowElement'", index, cells.length);
        const cell = make('td');
        if (index === -1 || index === cells.length) apply(appendChild, row, [cell]); else apply(insertBefore, row, [cell, cells[index]]);
        return cell;
    });
    method(R, 'deleteCell', 1, function (index) { deleteFrom(apply(rowCells, el(this, 'tr'), []), index, "'deleteCell' on 'HTMLTableRowElement'", arguments.length); });

    // ----- select -----
    const SEL = 'HTMLSelectElement';
    const optionsOf = get(HTMLSelectElement.prototype, 'options'), lengthOf = get(HTMLSelectElement.prototype, 'length');
    method(SEL, 'item', 1, function (index) {
        const options = apply(optionsOf, el(this, 'select'), []);
        need(1, arguments.length, "'item' on 'HTMLSelectElement'");
        const found = options[index >>> 0];
        return found === undefined ? null : found;
    });
    method(SEL, 'namedItem', 1, function (name) {
        const options = apply(optionsOf, el(this, 'select'), []);
        need(1, arguments.length, "'namedItem' on 'HTMLSelectElement'");
        name = '' + name;
        if (name === '') return null;
        for (let i = 0; i < options.length; i++) {
            const o = options[i];
            if (apply(getAttribute, o, ['id']) === name || apply(getAttribute, o, ['name']) === name) return o;
        }
        return null;
    });
    const createFragment = Document.prototype.createDocumentFragment, replaceChild = N.replaceChild;
    const OC = 'HTMLOptionsCollection';
    // `add(element, before)` of a select and of its options (HTML
    // §2.6.4.3): `before` is an HTML element, or else a number.
    function addOption(select, element, before, given, what) {
        need(1, given, what);
        if (!is(element, 'option', 'optgroup')) throw new TE("Failed to execute " + what + ": The provided value is not of type '(HTMLOptGroupElement or HTMLOptionElement)'.");
        let reference = null, index = null;
        if (before !== undefined && before !== null) {
            if (localOf(before) !== null) reference = before; else index = before | 0;
        }
        if (reference !== null && (reference === select || !apply(contains, select, [reference]))) throw new DOMException("Failed to execute " + what + ": The node before which the new node is to be inserted is not a descendant of this node.", 'NotFoundError');
        if (apply(contains, element, [select])) throw new DOMException("Failed to execute " + what + ": The new child element contains the parent.", 'HierarchyRequestError');
        if (index !== null) {
            const found = apply(optionsOf, select, [])[index];
            reference = found === undefined ? null : found;
        }
        const parent = reference !== null ? apply(parentOf, reference, []) : select;
        apply(insertBefore, parent, [element, reference]);
    }
    function removeOption(select, index) {
        const found = apply(optionsOf, select, [])[index | 0];
        if (found !== undefined) drop(found);
    }
    // New option elements go in as one fragment.
    function appendOptions(select, count) {
        const fragment = apply(createFragment, document, []);
        for (let i = 0; i < count; i++) apply(appendChild, fragment, [make('option')]);
        apply(appendChild, select, [fragment]);
    }
    function setLength(select, v) {
        const options = apply(optionsOf, select, []);
        const wanted = v >>> 0, count = options.length;
        if (wanted > count) {
            if (wanted > 100000) return;
            appendOptions(select, wanted - count);
        } else {
            const gone = [];
            for (let i = wanted; i < count; i++) gone[gone.length] = options[i];
            for (let i = 0; i < gone.length; i++) drop(gone[i]);
        }
    }
    const selectedIndex = describe(HTMLSelectElement.prototype, 'selectedIndex');
    method(SEL, 'add', 1, function (element, before) { addOption(el(this, 'select'), element, before, arguments.length, "'add' on 'HTMLSelectElement'"); });
    method(SEL, 'remove', 0, function (index) {
        const select = el(this, 'select');
        if (arguments.length === 0) { apply(removeSelf, select, []); return; }
        removeOption(select, index);
    });
    out[out.length] = [SEL, 'length', function () { return apply(lengthOf, this, []); }, function (v) { setLength(el(this, 'select'), v); }, null, 0, true];
    method(OC, 'add', 1, function (element, before) { addOption(ownerOf(this), element, before, arguments.length, "'add' on 'HTMLOptionsCollection'"); });
    method(OC, 'remove', 1, function (index) {
        const select = ownerOf(this);
        need(1, arguments.length, "'remove' on 'HTMLOptionsCollection'");
        removeOption(select, index);
    });
    accessor(OC, 'length', function () { return apply(lengthOf, ownerOf(this), []); }, function (v) { setLength(ownerOf(this), v); });
    accessor(OC, 'selectedIndex', function () { return apply(selectedIndex.get, ownerOf(this), []); }, function (v) { apply(selectedIndex.set, ownerOf(this), [v]); });
    // The indexed setter (`options[index] = option`).
    out.setOption = function (select, index, value) {
        if (value === null || value === undefined) { removeOption(select, index); return; }
        if (!is(value, 'option')) throw new TE("Failed to set an indexed property [" + index + "] on 'HTMLOptionsCollection': Failed to convert value to 'HTMLOptionElement'.");
        const options = apply(optionsOf, select, []), delta = index - options.length;
        if (delta > 0) appendOptions(select, delta);
        if (delta >= 0) { apply(appendChild, select, [value]); return; }
        const old = options[index];
        apply(replaceChild, apply(parentOf, old, []), [value, old]);
    };

    // ----- meter and progress -----
    const FLOAT = /^[ \t\n\f\r]*([+-]?(?:\d+\.?\d*(?:[eE][+-]?\d+)?|\.\d+(?:[eE][+-]?\d+)?))/;
    const execOf = RegExp.prototype.exec;
    function number(e, name, fallback) {
        const raw = apply(getAttribute, e, [name]);
        if (raw === null) return fallback;
        const found = apply(execOf, FLOAT, [raw]);
        if (found === null) return fallback;
        const n = +found[1];
        return n === n && n !== Infinity && n !== -Infinity ? n : fallback;
    }
    function clamp(v, low, high) { return v < low ? low : v > high ? high : v; }
    function double(v, what, iface) {
        v = +v;
        if (v !== v || v === Infinity || v === -Infinity) throw new TE("Failed to set the '" + what + "' property on '" + iface + "': The provided double value is non-finite.");
        return v;
    }
    function meter(e) {
        const min = number(e, 'min', 0), max = Math.max(number(e, 'max', 1), min);
        const value = clamp(number(e, 'value', 0), min, max);
        const low = clamp(number(e, 'low', min), min, max), high = clamp(number(e, 'high', max), low, max);
        return { min: min, max: max, value: value, low: low, high: high, optimum: clamp(number(e, 'optimum', (min + max) / 2), min, max) };
    }
    const meterParts = ['value', 'min', 'max', 'low', 'high', 'optimum'];
    for (let i = 0; i < meterParts.length; i++) {
        const name = meterParts[i];
        accessor('HTMLMeterElement', name, function () { return meter(el(this, 'meter'))[name]; }, function (v) { el(this, 'meter'); apply(setAttribute, this, [name, '' + double(v, name, 'HTMLMeterElement')]); });
    }
    function progressMax(e) { const m = number(e, 'max', 1); return m > 0 ? m : 1; }
    function progressValue(e) { const v = number(e, 'value', null); return v === null || v < 0 ? null : Math.min(v, progressMax(e)); }
    accessor('HTMLProgressElement', 'value', function () { const v = progressValue(el(this, 'progress')); return v === null ? 0 : v; }, function (v) { el(this, 'progress'); apply(setAttribute, this, ['value', '' + double(v, 'value', 'HTMLProgressElement')]); });
    accessor('HTMLProgressElement', 'max', function () { return progressMax(el(this, 'progress')); }, function (v) { el(this, 'progress'); v = double(v, 'max', 'HTMLProgressElement'); if (v > 0) apply(setAttribute, this, ['max', '' + v]); });
    accessor('HTMLProgressElement', 'position', function () { const e = el(this, 'progress'), v = progressValue(e); return v === null ? -1 : v / progressMax(e); });

    // ----- output, title, files -----
    const defaults = new WM();
    accessor('HTMLOutputElement', 'value', function () { return apply(textOf, el(this, 'output'), []); }, function (v) {
        const e = el(this, 'output');
        v = '' + v;
        if (!apply(wmHas, defaults, [e])) apply(wmSet, defaults, [e, apply(textOf, e, [])]);
        apply(setText, e, [v]);
    });
    accessor('HTMLOutputElement', 'defaultValue', function () {
        const e = el(this, 'output');
        return apply(wmHas, defaults, [e]) ? apply(wmGet, defaults, [e]) : apply(textOf, e, []);
    }, function (v) {
        const e = el(this, 'output');
        v = '' + v;
        if (apply(wmHas, defaults, [e])) apply(wmSet, defaults, [e, v]); else apply(setText, e, [v]);
    });
    accessor('HTMLTitleElement', 'text', function () { return apply(textOf, el(this, 'title'), []); }, function (v) { apply(setText, el(this, 'title'), ['' + v]); });
    const fileLists = new WM();
    const filesOf = get(DataTransfer.prototype, 'files');
    accessor('HTMLInputElement', 'files', function () {
        const e = el(this, 'input'), type = apply(getAttribute, e, ['type']);
        if (type === null || ('' + type).toLowerCase() !== 'file') return null;
        let list = apply(wmGet, fileLists, [e]);
        if (list === undefined) { list = apply(filesOf, new DataTransfer(), []); apply(wmSet, fileLists, [e, list]); }
        return list;
    }, function (v) {
        el(this, 'input');
        if (v !== null && !(isObject(v) && Object.prototype.toString.call(v) === '[object FileList]')) throw new TE("Failed to set the 'files' property on 'HTMLInputElement': Failed to convert value to 'FileList'.");
    });

    // ----- dialog -----
    const D = 'HTMLDialogElement';
    const modal = new WM();
    const returnValue = describe(HTMLDialogElement.prototype, 'returnValue');
    function close(dialog, result) {
        if (!apply(hasAttribute, dialog, ['open'])) return;
        apply(removeAttribute, dialog, ['open']);
        apply(wmDelete, modal, [dialog]);
        if (result !== undefined) apply(returnValue.set, dialog, ['' + result]);
        apply(setTimeout, undefined, [function () { fire(dialog, 'close', false); }, 0]);
    }
    function show(dialog, asModal, what) {
        if (apply(hasAttribute, dialog, ['open'])) {
            if (apply(wmHas, modal, [dialog]) === asModal) return;
            throw new DOMException("Failed to execute '" + what + "' on 'HTMLDialogElement': The dialog is already open as a " + (asModal ? 'non-modal' : 'modal') + " dialog.", 'InvalidStateError');
        }
        if (asModal && !apply(connectedOf, dialog, [])) throw new DOMException("Failed to execute 'showModal' on 'HTMLDialogElement': The element is not in a Document.", 'InvalidStateError');
        apply(setAttribute, dialog, ['open', '']);
        if (asModal) apply(wmSet, modal, [dialog, true]);
    }
    method(D, 'show', 0, function () { show(el(this, 'dialog'), false, 'show'); });
    method(D, 'showModal', 0, function () { show(el(this, 'dialog'), true, 'showModal'); });
    method(D, 'close', 0, function (result) { close(el(this, 'dialog'), result); });
    method(D, 'requestClose', 0, function (result) {
        const dialog = el(this, 'dialog');
        if (!apply(hasAttribute, dialog, ['open'])) return;
        if (fire(dialog, 'cancel', true)) close(dialog, result);
    });
    return out;
})"#;

pub(crate) fn interface_pair(name: &str, context: &mut Context) -> JsResult<Option<(JsObject, JsObject)>> {
    let Some(constructor) = context.global_object().get(JsString::from(name), context)?.as_object() else { return Ok(None) };
    let Some(proto) = constructor.get(js_string!("prototype"), context)?.as_object() else { return Ok(None) };
    Ok(Some((proto, constructor)))
}

fn define_accessor(proto: &JsObject, name: &str, get: NativeFunction, set: Option<NativeFunction>, force: bool, context: &mut Context) -> JsResult<()> {
    if !force && proto.has_own_property(JsString::from(name), context)? {
        return Ok(());
    }
    let get = getter(context, name, get);
    let mut descriptor = PropertyDescriptor::builder().get(get).enumerable(true).configurable(true);
    if let Some(set) = set {
        descriptor = descriptor.set(setter(context, name, set));
    }
    proto.define_property_or_throw(JsString::from(name), descriptor, context)?;
    Ok(())
}

fn define_method(proto: &JsObject, name: &str, length: usize, function: NativeFunction, context: &mut Context) -> JsResult<()> {
    let function = FunctionObjectBuilder::new(context.realm(), function).name(JsString::from(name)).length(length).build();
    proto.define_property_or_throw(
        JsString::from(name),
        PropertyDescriptor::builder().value(function).writable(true).enumerable(true).configurable(true),
        context,
    )?;
    Ok(())
}

/// A scripted member's function called as a native one: `toString` and
/// the stack show nothing of it.
fn trampoline(this: &JsValue, args: &[JsValue], function: &JsObject, context: &mut Context) -> JsResult<JsValue> {
    function.call(this, args, context)
}

/// `fire(element, type, cancelable)` for the scripted members: a trusted
/// event dispatched now; whether it was not cancelled.
fn fire(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(id) = node_id_of(args.get_or_undefined(0), context)? else { return Ok(true.into()) };
    let kind = args.get_or_undefined(1).to_string(context)?.to_std_string_escaped();
    let cancelable = args.get_or_undefined(2).to_boolean();
    let event = crate::events::new_event(&kind, UiEventInit { cancelable, ..UiEventInit::default() }, context)?;
    Ok(crate::events::dispatch(&event, EventTargetRef::Node(id), None, context)?.into())
}

/// Register the members; after every interface exists.
pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    let shared: SharedMembers = Rc::new(RefCell::new(MembersState::default()));
    {
        let mut state = shared.borrow_mut();
        let regexp = context.intrinsics().constructors().regexp().prototype();
        state.exec = regexp.get(js_string!("exec"), context)?.as_object();
        let date = context.intrinsics().constructors().date().prototype();
        state.get_time = date.get(js_string!("getTime"), context)?.as_object();
    }
    context.insert_data(shared);

    // ValidityState.
    let validity = crate::window::interface("ValidityState", None, context)?;
    for (index, name) in VALIDITY.into_iter().enumerate() {
        define_accessor(&validity, name, NativeFunction::from_copy_closure_with_captures(validity_get, index), None, true, context)?;
    }

    for (index, &(interface, name, _, kind)) in ROWS.iter().enumerate() {
        let Some((proto, _)) = interface_pair(interface, context)? else { continue };
        let read_only = matches!(kind, Kind::Const(_) | Kind::SelectType);
        let set = (!read_only).then(|| NativeFunction::from_copy_closure_with_captures(reflect_set, index));
        define_accessor(&proto, name, NativeFunction::from_copy_closure_with_captures(reflect_get, index), set, false, context)?;
    }
    for (index, spec) in SPECS.iter().enumerate() {
        let Some((proto, _)) = interface_pair(spec.interface, context)? else { continue };
        match spec.method {
            Some(length) => define_method(&proto, spec.name, length, NativeFunction::from_copy_closure_with_captures(special, (index, false)), context)?,
            None => {
                let set = spec.settable.then(|| NativeFunction::from_copy_closure_with_captures(special, (index, true)));
                define_accessor(&proto, spec.name, NativeFunction::from_copy_closure_with_captures(special, (index, false)), set, false, context)?;
            }
        }
    }

    // The scripted members, each behind a native function.
    let global = context.global_object();
    let fire: JsValue = FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(fire)).build().into();
    crate::dom::register_form_collections(context)?;
    let owner_of: JsValue = FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(crate::dom::options_owner)).build().into();
    let mut given = vec![global.get(js_string!("document"), context)?, fire, owner_of];
    for name in ["DataTransfer", "DOMException", "setTimeout"] {
        given.push(global.get(JsString::from(name), context)?);
    }
    let factory = context.eval(Source::from_bytes(SCRIPTED.as_bytes()))?;
    let Some(entries) = factory.as_object().map(|f| f.call(&JsValue::undefined(), &given, context)).transpose()?.and_then(|v| v.as_object()) else {
        return Ok(());
    };
    dom(context)?.borrow_mut().option_setter = entries.get(js_string!("setOption"), context)?.as_object();
    install(&entries, context)
}

/// Install scripted members: each entry of `entries` is `[interface,
/// member, getter, setter, method, length, force]`, and becomes a native
/// accessor or method of the interface's prototype (`force`: over one
/// that is there already).
pub(crate) fn install(entries: &JsObject, context: &mut Context) -> JsResult<()> {
    let count = entries.get(js_string!("length"), context)?.to_u32(context)?;
    for at in 0..count {
        let Some(entry) = entries.get(at, context)?.as_object() else { continue };
        let interface = entry.get(0u32, context)?.to_string(context)?.to_std_string_escaped();
        let name = entry.get(1u32, context)?.to_string(context)?.to_std_string_escaped();
        let Some((proto, _)) = interface_pair(&interface, context)? else { continue };
        let native = |value: JsValue| value.as_object().map(|f| NativeFunction::from_copy_closure_with_captures(trampoline, f));
        if let Some(function) = native(entry.get(4u32, context)?) {
            let length = entry.get(5u32, context)?.to_u32(context)? as usize;
            define_method(&proto, &name, length, function, context)?;
        } else if let Some(get) = native(entry.get(2u32, context)?) {
            let set = native(entry.get(3u32, context)?);
            let force = entry.get(6u32, context)?.to_boolean();
            define_accessor(&proto, &name, get, set, force, context)?;
        }
    }
    Ok(())
}
