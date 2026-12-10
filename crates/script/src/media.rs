//! The members of `HTMLAnchorElement` and `HTMLAreaElement` (HTML
//! §4.6.3: the hyperlink's URL and its parts), of `HTMLImageElement`
//! (§4.8.3), and the legacy constructors `Image` and `Option`.

use boa_engine::object::FunctionObjectBuilder;
use boa_engine::object::builtins::JsPromise;
use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsArgs, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, js_string};
use browser_dom::NodeId;
use browser_dom::image::RequestState;
use url::Url;

use crate::dom::{dom, dom_exception, flush_images, illegal_invocation, node_id_of, string_replace_all, wrap, write_attribute};
use crate::js_str;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UrlPart {
    Origin,
    Protocol,
    Username,
    Password,
    Host,
    Hostname,
    Port,
    Pathname,
    Search,
    Hash,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Member {
    /// A URL attribute: the URL it names, absolute; as written when it
    /// does not parse; empty when absent.
    Url(&'static str),
    Text(&'static str),
    Flag(&'static str),
    /// An enumerated attribute limited to known values, with what it
    /// reads when missing or invalid.
    Keyword(&'static str, &'static [&'static str], &'static str),
    /// A non-negative integer attribute (0 when absent or invalid).
    Unsigned(&'static str),
    /// `crossOrigin`: null when absent, `anonymous` for anything unknown.
    CrossOrigin,
    /// A part of the hyperlink's URL (`href` parsed against the base).
    Part(UrlPart),
    /// `a.text`: the text content.
    TextContent,
    /// `img.width` / `height`: the rendered size, else the natural one.
    Rendered(bool),
    Natural(bool),
    Complete,
    /// `img.x` / `y`.
    Position(bool),
}

const REFERRER: &[&str] = &[
    "no-referrer",
    "no-referrer-when-downgrade",
    "same-origin",
    "origin",
    "strict-origin",
    "origin-when-cross-origin",
    "strict-origin-when-cross-origin",
    "unsafe-url",
];

const LINK: &[(&str, Member)] = &[
    ("href", Member::Url("href")),
    ("origin", Member::Part(UrlPart::Origin)),
    ("protocol", Member::Part(UrlPart::Protocol)),
    ("username", Member::Part(UrlPart::Username)),
    ("password", Member::Part(UrlPart::Password)),
    ("host", Member::Part(UrlPart::Host)),
    ("hostname", Member::Part(UrlPart::Hostname)),
    ("port", Member::Part(UrlPart::Port)),
    ("pathname", Member::Part(UrlPart::Pathname)),
    ("search", Member::Part(UrlPart::Search)),
    ("hash", Member::Part(UrlPart::Hash)),
    ("target", Member::Text("target")),
    ("download", Member::Text("download")),
    ("ping", Member::Text("ping")),
    ("rel", Member::Text("rel")),
    ("referrerPolicy", Member::Keyword("referrerpolicy", REFERRER, "")),
    ("coords", Member::Text("coords")),
    ("shape", Member::Text("shape")),
];

const ANCHOR: &[(&str, Member)] = &[
    ("hreflang", Member::Text("hreflang")),
    ("type", Member::Text("type")),
    ("text", Member::TextContent),
    ("name", Member::Text("name")),
    ("rev", Member::Text("rev")),
    ("charset", Member::Text("charset")),
];

const AREA: &[(&str, Member)] = &[("alt", Member::Text("alt")), ("noHref", Member::Flag("nohref"))];

const IMAGE: &[(&str, Member)] = &[
    ("src", Member::Url("src")),
    ("srcset", Member::Text("srcset")),
    ("sizes", Member::Text("sizes")),
    ("alt", Member::Text("alt")),
    ("crossOrigin", Member::CrossOrigin),
    ("useMap", Member::Text("usemap")),
    ("isMap", Member::Flag("ismap")),
    ("decoding", Member::Keyword("decoding", &["sync", "async", "auto"], "auto")),
    ("loading", Member::Keyword("loading", &["lazy", "eager"], "eager")),
    ("fetchPriority", Member::Keyword("fetchpriority", &["high", "low", "auto"], "auto")),
    ("referrerPolicy", Member::Keyword("referrerpolicy", REFERRER, "")),
    ("name", Member::Text("name")),
    ("lowsrc", Member::Url("lowsrc")),
    ("longDesc", Member::Url("longdesc")),
    ("align", Member::Text("align")),
    ("border", Member::Text("border")),
    ("hspace", Member::Unsigned("hspace")),
    ("vspace", Member::Unsigned("vspace")),
    ("width", Member::Rendered(true)),
    ("height", Member::Rendered(false)),
    ("naturalWidth", Member::Natural(true)),
    ("naturalHeight", Member::Natural(false)),
    ("complete", Member::Complete),
    ("x", Member::Position(true)),
    ("y", Member::Position(false)),
];

const TABLES: [&[(&str, Member)]; 4] = [LINK, ANCHOR, AREA, IMAGE];

/// Which elements a table's members are for.
fn table_fits(table: usize, local: &str) -> bool {
    match table {
        0 => matches!(local, "a" | "area"),
        1 => local == "a",
        2 => local == "area",
        _ => local == "img",
    }
}

fn this_element(this: &JsValue, table: usize, context: &mut Context) -> JsResult<NodeId> {
    let id = node_id_of(this, context)?.ok_or_else(illegal_invocation)?;
    let shared = dom(context)?;
    let dom = shared.borrow();
    match dom.doc.element(id) {
        Some(e) if e.is_html() && table_fits(table, &e.name.local) => Ok(id),
        _ => Err(illegal_invocation()),
    }
}

fn attribute(id: NodeId, name: &str, context: &mut Context) -> JsResult<Option<String>> {
    Ok(dom(context)?.borrow().doc.element(id).and_then(|e| e.attr_ns("", name)).map(str::to_owned))
}

/// A URL attribute's value parsed against the document base URL.
fn resolve(id: NodeId, raw: &str, context: &mut Context) -> JsResult<Option<Url>> {
    // An element of a document other than the page's: that document's.
    let other = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        (!dom.doc.in_page_document(id)).then(|| dom.doc.node_base_url(id))
    };
    if let Some(base) = other {
        return Ok(match base {
            Some(base) => base.join(raw).ok(),
            None => Url::parse(raw).ok(),
        });
    }
    Ok(match crate::fetch::api_base_url(context)? {
        Some(base) => base.join(raw).ok(),
        None => Url::parse(raw).ok(),
    })
}

/// The image's density-corrected natural size, when its current request
/// has one (HTML §4.8.4.3).
fn natural(id: NodeId, context: &mut Context) -> JsResult<Option<(f64, f64)>> {
    let request = {
        let shared = dom(context)?;
        let dom = shared.borrow();
        dom.doc.image_data(id).map(|d| (d.current.url.clone(), d.current.density, d.current.state))
    };
    let Some((Some(url), density, RequestState::CompletelyAvailable | RequestState::PartiallyAvailable)) = request else { return Ok(None) };
    let Some((w, h)) = crate::view::natural_size(&url, context)? else { return Ok(None) };
    let density = if density > 0.0 { density } else { 1.0 };
    Ok(Some(((f64::from(w) / density).round(), (f64::from(h) / density).round())))
}

fn get(this: &JsValue, _: &[JsValue], at: &(usize, usize), context: &mut Context) -> JsResult<JsValue> {
    let id = this_element(this, at.0, context)?;
    Ok(match TABLES[at.0][at.1].1 {
        Member::Url(name) => match attribute(id, name, context)? {
            None => js_str(""),
            Some(raw) => js_str(&resolve(id, &raw, context)?.map_or(raw, |u| u.to_string())),
        },
        Member::Text(name) => js_str(&attribute(id, name, context)?.unwrap_or_default()),
        Member::Flag(name) => attribute(id, name, context)?.is_some().into(),
        Member::Keyword(name, known, missing) => {
            let value = attribute(id, name, context)?;
            js_str(value.and_then(|v| known.iter().find(|k| k.eq_ignore_ascii_case(&v)).copied()).unwrap_or(missing))
        }
        Member::Unsigned(name) => attribute(id, name, context)?
            .and_then(|v| browser_dom::parse_html_integer(&v))
            .filter(|n| (0..=i64::from(i32::MAX)).contains(n))
            .map_or(0, |n| n as i32)
            .into(),
        Member::CrossOrigin => match attribute(id, "crossorigin", context)? {
            None => JsValue::null(),
            Some(v) if v.eq_ignore_ascii_case("use-credentials") => js_str("use-credentials"),
            Some(_) => js_str("anonymous"),
        },
        Member::Part(part) => {
            let url = match attribute(id, "href", context)? {
                Some(raw) => resolve(id, &raw, context)?,
                None => None,
            };
            use url::quirks as q;
            js_str(&match (&url, part) {
                (None, UrlPart::Protocol) => ":".to_owned(),
                (None, _) => String::new(),
                (Some(u), UrlPart::Origin) => q::origin(u),
                (Some(u), UrlPart::Protocol) => q::protocol(u).to_owned(),
                (Some(u), UrlPart::Username) => q::username(u).to_owned(),
                (Some(u), UrlPart::Password) => q::password(u).to_owned(),
                (Some(u), UrlPart::Host) => q::host(u).to_owned(),
                (Some(u), UrlPart::Hostname) => q::hostname(u).to_owned(),
                (Some(u), UrlPart::Port) => q::port(u).to_owned(),
                (Some(u), UrlPart::Pathname) => q::pathname(u).to_owned(),
                (Some(u), UrlPart::Search) => q::search(u).to_owned(),
                (Some(u), UrlPart::Hash) => q::hash(u).to_owned(),
            })
        }
        Member::TextContent => js_str(&dom(context)?.borrow().doc.text_content(id)),
        // The rendered size when it has a box, else the natural one, else 0.
        Member::Rendered(width) => match crate::view::rendered_boxes(id, context)? {
            Some((_, content)) => f64::from(if width { content.width } else { content.height }.round()).into(),
            None => natural(id, context)?.map_or(0.0, |(w, h)| if width { w } else { h }).into(),
        },
        Member::Natural(width) => natural(id, context)?.map_or(0.0, |(w, h)| if width { w } else { h }).into(),
        Member::Complete => {
            let (src, srcset) = (attribute(id, "src", context)?, attribute(id, "srcset", context)?);
            let shared = dom(context)?;
            let dom = shared.borrow();
            let settled = dom.doc.image_data(id).is_some_and(|d| {
                d.pending.is_none() && matches!(d.current.state, RequestState::CompletelyAvailable | RequestState::Broken)
            });
            ((srcset.is_none() && src.as_deref().is_none_or(str::is_empty)) || settled).into()
        }
        Member::Position(x) => match crate::view::rendered_boxes(id, context)? {
            Some((border, _)) => f64::from(if x { border.x } else { border.y }.round()).into(),
            None => 0.into(),
        },
    })
}

fn set(this: &JsValue, args: &[JsValue], at: &(usize, usize), context: &mut Context) -> JsResult<JsValue> {
    let id = this_element(this, at.0, context)?;
    let given = args.get_or_undefined(0);
    let text = |context: &mut Context| -> JsResult<String> { Ok(given.to_string(context)?.to_std_string_escaped()) };
    // The attribute and what it becomes (`None` removes it).
    let (name, value): (&str, Option<String>) = match TABLES[at.0][at.1].1 {
        Member::Url(name) | Member::Text(name) | Member::Keyword(name, ..) => (name, Some(text(context)?)),
        Member::Flag(name) => (name, given.to_boolean().then(String::new)),
        Member::Unsigned(name) => (name, Some(given.to_u32(context)?.min(i32::MAX as u32).to_string())),
        Member::Rendered(width) => (if width { "width" } else { "height" }, Some(given.to_u32(context)?.min(i32::MAX as u32).to_string())),
        Member::CrossOrigin => ("crossorigin", if given.is_null() { None } else { Some(text(context)?) }),
        // A part of the URL: the `href` with that part changed; nothing
        // when the `href` does not parse.
        Member::Part(part) => {
            let value = text(context)?;
            let Some(mut url) = (match attribute(id, "href", context)? {
                Some(raw) => resolve(id, &raw, context)?,
                None => None,
            }) else {
                return Ok(JsValue::undefined());
            };
            use url::quirks as q;
            match part {
                UrlPart::Origin => return Ok(JsValue::undefined()),
                UrlPart::Protocol => {
                    let _ = q::set_protocol(&mut url, &value);
                }
                UrlPart::Username => {
                    let _ = q::set_username(&mut url, &value);
                }
                UrlPart::Password => {
                    let _ = q::set_password(&mut url, &value);
                }
                UrlPart::Host => {
                    let _ = q::set_host(&mut url, &value);
                }
                UrlPart::Hostname => {
                    let _ = q::set_hostname(&mut url, &value);
                }
                UrlPart::Port => {
                    let _ = q::set_port(&mut url, &value);
                }
                UrlPart::Pathname => q::set_pathname(&mut url, &value),
                UrlPart::Search => q::set_search(&mut url, &value),
                UrlPart::Hash => q::set_hash(&mut url, &value),
            }
            ("href", Some(url.to_string()))
        }
        Member::TextContent => {
            let value = text(context)?;
            return crate::custom::with_reactions(context, |context| {
                let shared = dom(context)?;
                string_replace_all(&mut shared.borrow_mut(), id, &value);
                flush_images(context);
                crate::observers::drain(context);
                Ok(JsValue::undefined())
            });
        }
        Member::Natural(_) | Member::Complete | Member::Position(_) => return Ok(JsValue::undefined()),
    };
    crate::custom::with_reactions(context, |context| {
        let shared = dom(context)?;
        write_attribute(&mut shared.borrow_mut(), id, "", None, name, value.as_deref());
        flush_images(context);
        crate::observers::drain(context);
        Ok(JsValue::undefined())
    })
}

/// A hyperlink's `toString()`: its `href`.
fn link_to_string(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    get(this, args, &(0, 0), context)
}

/// `img.decode()`: resolved once the image is ready to draw, rejected
/// with an `EncodingError` when there is none or it is broken; an image
/// still loading settles with its `load` or `error`.
fn decode(this: &JsValue, _: &[JsValue], waiter: &JsObject, context: &mut Context) -> JsResult<JsValue> {
    let id = this_element(this, 3, context)?;
    let state = dom(context)?.borrow().doc.image_data(id).map(|d| (d.current.state, d.pending.is_some()));
    let failed = |context: &mut Context| dom_exception("EncodingError", "The source image cannot be decoded.", context);
    match state {
        Some((RequestState::CompletelyAvailable, false)) => Ok(JsPromise::resolve(JsValue::undefined(), context)?.into()),
        None | Some((RequestState::Broken, false)) => {
            let err = failed(context);
            Ok(JsPromise::reject(err, context)?.into())
        }
        Some(_) => {
            let err = failed(context).into_opaque(context)?;
            waiter.call(&JsValue::undefined(), &[this.clone(), err], context)
        }
    }
}

/// `new Image(width, height)`: an `img` element with those attributes.
fn image_constructor(new_target: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if new_target.is_undefined() {
        return Err(JsNativeError::typ().with_message("Failed to construct 'Image': Please use the 'new' operator, this DOM object constructor cannot be called as a function.").into());
    }
    let sizes = [("width", args.first()), ("height", args.get(1))];
    let mut values = Vec::new();
    for (name, arg) in sizes {
        if let Some(arg) = arg.filter(|a| !a.is_undefined()) {
            values.push((name, arg.to_u32(context)?.to_string()));
        }
    }
    let shared = dom(context)?;
    let id = {
        let mut dom = shared.borrow_mut();
        dom.generation += 1;
        let id = dom.doc.create_html_element("img");
        for (name, value) in &values {
            write_attribute(&mut dom, id, "", None, name, Some(value));
        }
        id
    };
    flush_images(context);
    wrap(id, context)
}

/// `new Audio(src)`: an `audio` element with `preload=auto`, and `src`
/// when one is given.
fn audio_constructor(new_target: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if new_target.is_undefined() {
        return Err(JsNativeError::typ().with_message("Failed to construct 'Audio': Please use the 'new' operator, this DOM object constructor cannot be called as a function.").into());
    }
    let src = match args.first().filter(|a| !a.is_undefined()) {
        Some(s) => Some(s.to_string(context)?.to_std_string_escaped()),
        None => None,
    };
    let shared = dom(context)?;
    let id = {
        let mut dom = shared.borrow_mut();
        dom.generation += 1;
        let id = dom.doc.create_html_element("audio");
        write_attribute(&mut dom, id, "", None, "preload", Some("auto"));
        if let Some(src) = &src {
            write_attribute(&mut dom, id, "", None, "src", Some(src));
        }
        id
    };
    wrap(id, context)
}

/// `new Option(text, value, defaultSelected, selected)`.
fn option_constructor(new_target: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if new_target.is_undefined() {
        return Err(JsNativeError::typ().with_message("Failed to construct 'Option': Please use the 'new' operator, this DOM object constructor cannot be called as a function.").into());
    }
    let text = match args.first().filter(|a| !a.is_undefined()) {
        Some(t) => t.to_string(context)?.to_std_string_escaped(),
        None => String::new(),
    };
    let value = match args.get(1).filter(|a| !a.is_undefined()) {
        Some(v) => Some(v.to_string(context)?.to_std_string_escaped()),
        None => None,
    };
    let (default_selected, selected) = (args.get_or_undefined(2).to_boolean(), args.get_or_undefined(3).to_boolean());
    let shared = dom(context)?;
    let id = {
        let mut dom = shared.borrow_mut();
        dom.generation += 1;
        let id = dom.doc.create_html_element("option");
        if !text.is_empty() {
            let node = dom.doc.create_text(text);
            dom.doc.append_child(id, node);
        }
        if let Some(value) = &value {
            write_attribute(&mut dom, id, "", None, "value", Some(value));
        }
        if default_selected {
            write_attribute(&mut dom, id, "", None, "selected", Some(""));
        }
        id
    };
    let option = wrap(id, context)?;
    // Its selectedness is what the fourth argument says, whatever the
    // `selected` attribute just made it.
    if let Some(object) = option.as_object() {
        object.set(js_string!("selected"), selected, false, context)?;
    }
    Ok(option)
}

fn interface_prototype(name: &str, context: &mut Context) -> JsResult<Option<JsObject>> {
    let constructor = context.global_object().get(JsString::from(name), context)?;
    let Some(constructor) = constructor.as_object() else { return Ok(None) };
    Ok(constructor.get(js_string!("prototype"), context)?.as_object())
}

fn define_members(prototype: &JsObject, table: usize, context: &mut Context) -> JsResult<()> {
    for (index, (name, member)) in TABLES[table].iter().enumerate() {
        let getter = crate::getter(context, name, NativeFunction::from_copy_closure_with_captures(get, (table, index)));
        let mut descriptor = PropertyDescriptor::builder().get(getter).enumerable(true).configurable(true);
        let read_only = matches!(member, Member::Part(UrlPart::Origin) | Member::Natural(_) | Member::Complete | Member::Position(_));
        if !read_only {
            descriptor = descriptor.set(crate::setter(context, name, NativeFunction::from_copy_closure_with_captures(set, (table, index))));
        }
        prototype.define_property_or_throw(JsString::from(*name), descriptor, context)?;
    }
    Ok(())
}

fn define_method(object: &JsObject, name: &str, length: usize, f: NativeFunction, context: &mut Context) -> JsResult<()> {
    let function = FunctionObjectBuilder::new(context.realm(), f).name(JsString::from(name)).length(length).build();
    object.define_property_or_throw(
        JsString::from(name),
        PropertyDescriptor::builder().value(function).writable(true).enumerable(true).configurable(true),
        context,
    )?;
    Ok(())
}

/// A legacy factory function (`Image`, `Option`): a constructor on
/// `window` whose `prototype` is the interface's.
fn define_factory(name: &str, length: usize, f: NativeFunction, prototype: &JsObject, context: &mut Context) -> JsResult<()> {
    let function: JsObject = FunctionObjectBuilder::new(context.realm(), f).name(JsString::from(name)).length(length).constructor(true).build().into();
    function.define_property_or_throw(
        js_string!("prototype"),
        PropertyDescriptor::builder().value(prototype.clone()).writable(false).enumerable(false).configurable(false),
        context,
    )?;
    context.global_object().define_property_or_throw(
        JsString::from(name),
        PropertyDescriptor::builder().value(function).writable(true).enumerable(false).configurable(true),
        context,
    )?;
    Ok(())
}

pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    if let Some(anchor) = interface_prototype("HTMLAnchorElement", context)? {
        define_members(&anchor, 0, context)?;
        define_members(&anchor, 1, context)?;
        define_method(&anchor, "toString", 0, NativeFunction::from_fn_ptr(link_to_string), context)?;
    }
    if let Some(area) = interface_prototype("HTMLAreaElement", context)? {
        define_members(&area, 0, context)?;
        define_members(&area, 2, context)?;
        define_method(&area, "toString", 0, NativeFunction::from_fn_ptr(link_to_string), context)?;
    }
    if let Some(image) = interface_prototype("HTMLImageElement", context)? {
        define_members(&image, 3, context)?;
        // What `decode()` returns for an image still loading: a promise
        // its `load` resolves and its `error` rejects.
        let waiter = context.eval(boa_engine::Source::from_bytes(
            "(function (img, err) { return new Promise(function (resolve, reject) { \
               img.addEventListener('load', function () { resolve(); }, { once: true }); \
               img.addEventListener('error', function () { reject(err); }, { once: true }); }); })",
        ))?;
        if let Some(waiter) = waiter.as_object() {
            define_method(&image, "decode", 0, NativeFunction::from_copy_closure_with_captures(decode, waiter), context)?;
        }
        define_factory("Image", 0, NativeFunction::from_fn_ptr(image_constructor), &image, context)?;
    }
    if let Some(option) = interface_prototype("HTMLOptionElement", context)? {
        define_factory("Option", 0, NativeFunction::from_fn_ptr(option_constructor), &option, context)?;
    }
    if let Some(audio) = interface_prototype("HTMLAudioElement", context)? {
        define_factory("Audio", 0, NativeFunction::from_fn_ptr(audio_constructor), &audio, context)?;
    }
    Ok(())
}
