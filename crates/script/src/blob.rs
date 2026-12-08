//! `Blob` and `File` (File API §3, §4; "Working sites first" line 19f-1).
//!
//! A blob is a span of immutable bytes and a type; `slice()` shares the
//! bytes. A `File` is a blob with a name and a time. Both are one native
//! data type (`BlobData`), told apart by `file`; `File.prototype` inherits
//! from `Blob.prototype`.
//!
//! What takes and returns them lives with its owner: bodies and `blob()`
//! in `fetch.rs`, `XMLHttpRequest`'s `blob` response in `xhr.rs`,
//! `FormData`'s file entries in `forms.rs`.
//! SKIPPED: `Blob.prototype.stream()` (there are no streams yet).

use std::cell::RefCell;
use std::rc::Rc;

use boa_engine::class::{Class, ClassBuilder};
use boa_engine::object::FunctionObjectBuilder;
use boa_engine::object::builtins::{JsArray, JsArrayBuffer, JsDataView, JsPromise, JsSharedArrayBuffer, JsTypedArray, JsUint8Array};
use boa_engine::property::{Attribute, PropertyDescriptor};
use boa_engine::{Context, JsArgs, JsData, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, Source, js_string};
use boa_gc::{Finalize, Trace};

use crate::dom::{illegal_invocation, prototype_of};
use crate::{getter, js_str};

const ATTR: Attribute = Attribute::ENUMERABLE.union(Attribute::CONFIGURABLE);

fn type_error(message: impl Into<String>) -> JsError {
    JsNativeError::typ().with_message(message.into()).into()
}

/// What makes a blob a `File`.
#[derive(Debug, Clone)]
struct FileInfo {
    name: String,
    /// Milliseconds since the Unix epoch (a WebIDL `long long`).
    last_modified: i64,
}

/// A `Blob` or a `File`: `bytes[start..end]` and a type.
#[derive(Debug, Trace, Finalize, JsData)]
pub(crate) struct BlobData {
    #[unsafe_ignore_trace]
    bytes: Rc<[u8]>,
    #[unsafe_ignore_trace]
    start: usize,
    #[unsafe_ignore_trace]
    end: usize,
    #[unsafe_ignore_trace]
    mime: String,
    #[unsafe_ignore_trace]
    file: Option<FileInfo>,
}

impl BlobData {
    fn span(&self) -> &[u8] {
        self.bytes.get(self.start..self.end).unwrap_or(&[])
    }
}

/// The realm's helpers: the sequence conversion of `blobParts` (it needs
/// the iteration protocol) and the conversion of one part.
#[derive(Debug, Clone, Trace, Finalize, JsData)]
struct BlobHelpers {
    parts: JsObject,
    convert: JsValue,
    /// The parts converted so far, one list per constructor call whose
    /// sequence conversion is under way.
    #[unsafe_ignore_trace]
    stack: Rc<RefCell<Vec<Vec<Part>>>>,
}

/// The current time as a `File`'s `lastModified` has it.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

// ----- what the other modules use -----

/// Whether the object is a `Blob` (a `File` is one).
pub(crate) fn is_blob(object: &JsObject) -> bool {
    object.is::<BlobData>()
}

pub(crate) fn is_file(object: &JsObject) -> bool {
    object.downcast_ref::<BlobData>().is_some_and(|b| b.file.is_some())
}

/// A blob's bytes and type; `None` for any other object.
pub(crate) fn blob_contents(object: &JsObject) -> Option<(Vec<u8>, String)> {
    let blob = object.downcast_ref::<BlobData>()?;
    Some((blob.span().to_vec(), blob.mime.clone()))
}

/// A file's name; `None` for a plain blob and any other object.
pub(crate) fn file_name(object: &JsObject) -> Option<String> {
    object.downcast_ref::<BlobData>()?.file.as_ref().map(|f| f.name.clone())
}

/// A new `Blob` of these bytes.
pub(crate) fn new_blob(bytes: Vec<u8>, mime: String, context: &mut Context) -> JsResult<JsObject> {
    let end = bytes.len();
    let proto = prototype_of::<BlobData>(context)?;
    Ok(JsObject::from_proto_and_data(
        proto,
        BlobData {
            bytes: Rc::from(bytes),
            start: 0,
            end,
            mime,
            file: None,
        },
    ))
}

/// A new `File` of these bytes, last modified now.
pub(crate) fn new_file(bytes: Vec<u8>, name: String, mime: String, context: &mut Context) -> JsResult<JsObject> {
    let end = bytes.len();
    let proto = prototype_of::<FileClass>(context)?;
    Ok(JsObject::from_proto_and_data(
        proto,
        BlobData {
            bytes: Rc::from(bytes),
            start: 0,
            end,
            mime,
            file: Some(FileInfo { name, last_modified: now_ms() }),
        },
    ))
}

/// A new `File` over the same bytes as `blob` with its type, under
/// `name`: what `FormData` makes of a `Blob`, or of a `File` given another
/// name (which keeps its time). `None` when `blob` is no blob.
pub(crate) fn file_from_blob(blob: &JsObject, name: String, context: &mut Context) -> JsResult<Option<JsObject>> {
    let data = {
        let Some(b) = blob.downcast_ref::<BlobData>() else { return Ok(None) };
        BlobData {
            bytes: b.bytes.clone(),
            start: b.start,
            end: b.end,
            mime: b.mime.clone(),
            file: Some(FileInfo {
                name,
                last_modified: b.file.as_ref().map_or_else(now_ms, |f| f.last_modified),
            }),
        }
    };
    let proto = prototype_of::<FileClass>(context)?;
    Ok(Some(JsObject::from_proto_and_data(proto, data)))
}

/// A blob as a node of the structured serialization (`history.rs`); null
/// for any other object. Within the realm (`raw`): `["K", copy]`, a new
/// object of the same interface over the same bytes. For storage:
/// `["k", type, bytes, name, lastModified]`, the bytes one code unit
/// each, the last two null for a blob that is no file.
pub(crate) fn clone_node(object: &JsObject, raw: bool, context: &mut Context) -> JsResult<JsValue> {
    let copy = {
        let Some(b) = object.downcast_ref::<BlobData>() else { return Ok(JsValue::null()) };
        BlobData {
            bytes: b.bytes.clone(),
            start: b.start,
            end: b.end,
            mime: b.mime.clone(),
            file: b.file.clone(),
        }
    };
    if raw {
        let proto = if copy.file.is_some() { prototype_of::<FileClass>(context)? } else { prototype_of::<BlobData>(context)? };
        let copy = JsObject::from_proto_and_data(proto, copy);
        return Ok(JsArray::from_iter([js_str("K"), copy.into()], context).into());
    }
    let units: Vec<u16> = copy.span().iter().map(|&b| u16::from(b)).collect();
    let (name, time) = match &copy.file {
        Some(f) => (js_str(&f.name), JsValue::from(f.last_modified as f64)),
        None => (JsValue::null(), JsValue::null()),
    };
    Ok(JsArray::from_iter([js_str("k"), js_str(&copy.mime), JsString::from(units.as_slice()).into(), name, time], context).into())
}

/// The blob a stored node stands for: `(type, bytes, name, lastModified)`.
pub(crate) fn from_clone_node(args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let mime = args.get_or_undefined(0).to_string(context)?.to_std_string_lossy();
    let bytes: Vec<u8> = args.get_or_undefined(1).to_string(context)?.to_vec().into_iter().map(|u| u as u8).collect();
    let file = match args.get_or_undefined(2) {
        v if v.is_null_or_undefined() => None,
        v => Some(FileInfo {
            name: v.to_string(context)?.to_std_string_lossy(),
            last_modified: to_long_long(args.get_or_undefined(3).to_number(context)?),
        }),
    };
    let proto = if file.is_some() { prototype_of::<FileClass>(context)? } else { prototype_of::<BlobData>(context)? };
    let end = bytes.len();
    Ok(JsObject::from_proto_and_data(
        proto,
        BlobData {
            bytes: Rc::from(bytes),
            start: 0,
            end,
            mime,
            file,
        },
    )
    .into())
}

// ----- the constructors' steps -----

/// One converted element of `blobParts`.
#[derive(Debug)]
enum Part {
    Bytes(Rc<[u8]>, usize, usize),
    Text(String),
}

/// A `type` as the constructors and `slice()` keep it: empty when any
/// code point is outside U+0020 to U+007E, else in ASCII lower case.
fn normalize_type(text: &str) -> String {
    if text.chars().all(|c| (' '..='~').contains(&c)) { text.to_ascii_lowercase() } else { String::new() }
}

/// "Convert line endings to native": CR LF, a lone CR and a lone LF each
/// become the platform's line ending.
fn to_native_line_endings(text: &str) -> String {
    let native = if cfg!(windows) { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str(native);
            }
            '\n' => out.push_str(native),
            c => out.push(c),
        }
    }
    out
}

/// One element of `blobParts` (WebIDL's union `BufferSource or Blob or
/// USVString`): a blob's bytes, a copy of a buffer's or a view's bytes as
/// they are now, anything else its string. A `SharedArrayBuffer` and a
/// view on one are refused (the union's buffer types are not
/// `[AllowShared]`).
fn part_of(part: &JsValue, context: &mut Context) -> JsResult<Part> {
    let shared = || type_error("Failed to construct 'Blob': The provided ArrayBuffer value must not be shared.");
    if let Some(object) = part.as_object() {
        if let Some(blob) = object.downcast_ref::<BlobData>() {
            return Ok(Part::Bytes(blob.bytes.clone(), blob.start, blob.end));
        }
        if JsSharedArrayBuffer::from_object(object.clone()).is_ok() {
            return Err(shared());
        }
        if let Ok(buffer) = JsArrayBuffer::from_object(object.clone()) {
            let bytes = buffer.to_vec().unwrap_or_default();
            let end = bytes.len();
            return Ok(Part::Bytes(Rc::from(bytes), 0, end));
        }
        let view = if let Ok(view) = JsTypedArray::from_object(object.clone()) {
            Some((view.buffer(context)?, view.byte_offset(context)?, view.byte_length(context)?))
        } else if let Ok(view) = JsDataView::from_object(object.clone()) {
            Some((view.buffer(context)?, view.byte_offset(context)? as usize, view.byte_length(context)? as usize))
        } else {
            None
        };
        if let Some((buffer, offset, length)) = view {
            let Some(buffer) = buffer.as_object().and_then(|b| JsArrayBuffer::from_object(b).ok()) else {
                return Err(shared());
            };
            let all = buffer.to_vec().unwrap_or_default();
            let bytes: Rc<[u8]> = Rc::from(all.get(offset..offset + length).unwrap_or(&[]));
            let end = bytes.len();
            return Ok(Part::Bytes(bytes, 0, end));
        }
    }
    Ok(Part::Text(part.to_string(context)?.to_std_string_lossy()))
}

/// What the sequence conversion calls for each element as it steps: the
/// element is converted there and then, and kept for the constructor
/// whose conversion is under way (the innermost: a part's `toString` may
/// itself construct a blob).
fn convert_part(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let part = part_of(args.get_or_undefined(0), context)?;
    if let Some(helpers) = context.get_data::<BlobHelpers>()
        && let Some(parts) = helpers.stack.borrow_mut().last_mut()
    {
        parts.push(part);
    }
    Ok(JsValue::undefined())
}

/// WebIDL's `sequence<BlobPart>` conversion of a constructor's first
/// argument: the value is iterated and each element converted as it comes.
fn collect_parts(sequence: &JsValue, what: &str, context: &mut Context) -> JsResult<Vec<Part>> {
    if !sequence.is_object() {
        return Err(type_error(format!("Failed to construct '{what}': The provided value cannot be converted to a sequence.")));
    }
    let helpers = context
        .get_data::<BlobHelpers>()
        .cloned()
        .ok_or_else(|| JsError::from(JsNativeError::error().with_message("Blob helpers")))?;
    helpers.stack.borrow_mut().push(Vec::new());
    let result = helpers.parts.call(
        &JsValue::undefined(),
        &[sequence.clone(), helpers.convert.clone(), js_str(&format!("Failed to construct '{what}'"))],
        context,
    );
    let parts = helpers.stack.borrow_mut().pop().unwrap_or_default();
    result?;
    Ok(parts)
}

/// The members of a `BlobPropertyBag`, read in WebIDL's order (`endings`,
/// then `type`): whether line endings become native, the type, and the
/// dictionary itself for the members a `FilePropertyBag` adds.
fn read_options(options: &JsValue, what: &str, context: &mut Context) -> JsResult<(bool, String, Option<JsObject>)> {
    if options.is_null_or_undefined() {
        return Ok((false, String::new(), None));
    }
    let Some(object) = options.as_object() else {
        return Err(type_error(format!("Failed to construct '{what}': The provided value is not of type '{what}PropertyBag'.")));
    };
    let mut native = false;
    let endings = object.get(js_string!("endings"), context)?;
    if !endings.is_undefined() {
        let text = endings.to_string(context)?.to_std_string_lossy();
        native = match text.as_str() {
            "transparent" => false,
            "native" => true,
            _ => {
                return Err(type_error(format!(
                    "Failed to construct '{what}': Failed to read the 'endings' property from 'BlobPropertyBag': The provided value '{text}' is not a valid enum value of type EndingType."
                )));
            }
        };
    }
    let mut mime = String::new();
    let kind = object.get(js_string!("type"), context)?;
    if !kind.is_undefined() {
        mime = normalize_type(&kind.to_string(context)?.to_std_string_lossy());
    }
    Ok((native, mime, Some(object)))
}

fn assemble(parts: Vec<Part>, native: bool) -> Rc<[u8]> {
    let mut out: Vec<u8> = Vec::new();
    for part in parts {
        match part {
            Part::Bytes(bytes, start, end) => out.extend_from_slice(bytes.get(start..end).unwrap_or(&[])),
            Part::Text(text) if native => out.extend_from_slice(to_native_line_endings(&text).as_bytes()),
            Part::Text(text) => out.extend_from_slice(text.as_bytes()),
        }
    }
    Rc::from(out)
}

/// The prototype a constructor call's object gets: `new.target.prototype`
/// when it is an object (a subclass), else the class's own.
fn new_target_prototype<C: Class>(new_target: &JsValue, context: &mut Context) -> JsResult<JsObject> {
    let from_target = match new_target.as_object() {
        Some(o) => o.get(js_string!("prototype"), context)?.as_object(),
        None => None,
    };
    match from_target {
        Some(p) => Ok(p),
        None => prototype_of::<C>(context),
    }
}

impl Class for BlobData {
    const NAME: &'static str = "Blob";
    const LENGTH: usize = 0;

    fn init(class: &mut ClassBuilder<'_>) -> JsResult<()> {
        let size = getter(class.context(), "size", NativeFunction::from_fn_ptr(blob_size));
        class.accessor(js_string!("size"), Some(size), None, ATTR);
        let kind = getter(class.context(), "type", NativeFunction::from_fn_ptr(blob_type));
        class.accessor(js_string!("type"), Some(kind), None, ATTR);
        Ok(())
    }

    fn data_constructor(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<Self> {
        Err(type_error("Illegal constructor"))
    }

    /// `new Blob(blobParts, options)`.
    fn construct(new_target: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsObject> {
        if new_target.is_undefined() {
            return Err(type_error(
                "Failed to construct 'Blob': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            ));
        }
        let parts = match args.get_or_undefined(0) {
            v if v.is_undefined() => Vec::new(),
            v => collect_parts(v, "Blob", context)?,
        };
        let (native, mime, _) = read_options(args.get_or_undefined(1), "Blob", context)?;
        let bytes = assemble(parts, native);
        let proto = new_target_prototype::<Self>(new_target, context)?;
        Ok(JsObject::from_proto_and_data(
            proto,
            BlobData {
                start: 0,
                end: bytes.len(),
                bytes,
                mime,
                file: None,
            },
        ))
    }
}

/// The `File` interface: its objects hold a `BlobData`.
#[derive(Debug, Trace, Finalize, JsData)]
struct FileClass;

/// WebIDL's conversion to a `long long`: the integer part modulo 2^64,
/// read as signed; not a finite number, zero.
fn to_long_long(number: f64) -> i64 {
    if !number.is_finite() {
        return 0;
    }
    const TWO_64: f64 = 18_446_744_073_709_551_616.0;
    const TWO_63: f64 = 9_223_372_036_854_775_808.0;
    let integer = number.trunc();
    // In range: itself (the modulo below would lose a small negative
    // number's digits beside 2^64).
    if (-TWO_63..TWO_63).contains(&integer) {
        return integer as i64;
    }
    let wrapped = integer.rem_euclid(TWO_64);
    if wrapped >= TWO_63 { (wrapped - TWO_64) as i64 } else { wrapped as i64 }
}

impl Class for FileClass {
    const NAME: &'static str = "File";
    const LENGTH: usize = 2;

    fn init(class: &mut ClassBuilder<'_>) -> JsResult<()> {
        for (name, which) in [("name", 0u8), ("lastModified", 1), ("webkitRelativePath", 2)] {
            let get = getter(class.context(), name, NativeFunction::from_copy_closure_with_captures(file_get, which));
            class.accessor(JsString::from(name), Some(get), None, ATTR);
        }
        Ok(())
    }

    fn data_constructor(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<Self> {
        Err(type_error("Illegal constructor"))
    }

    /// `new File(fileBits, fileName, options)`.
    fn construct(new_target: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsObject> {
        if new_target.is_undefined() {
            return Err(type_error(
                "Failed to construct 'File': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            ));
        }
        if args.len() < 2 {
            return Err(type_error(format!("Failed to construct 'File': 2 arguments required, but only {} present.", args.len())));
        }
        let parts = collect_parts(&args[0], "File", context)?;
        let name = args[1].to_string(context)?.to_std_string_lossy();
        let (native, mime, options) = read_options(args.get_or_undefined(2), "File", context)?;
        let mut last_modified = None;
        if let Some(options) = options {
            let value = options.get(js_string!("lastModified"), context)?;
            if !value.is_undefined() {
                last_modified = Some(to_long_long(value.to_number(context)?));
            }
        }
        let bytes = assemble(parts, native);
        let proto = new_target_prototype::<Self>(new_target, context)?;
        Ok(JsObject::from_proto_and_data(
            proto,
            BlobData {
                start: 0,
                end: bytes.len(),
                bytes,
                mime,
                file: Some(FileInfo {
                    name,
                    last_modified: last_modified.unwrap_or_else(now_ms),
                }),
            },
        ))
    }
}

// ----- members -----

fn this_blob(this: &JsValue) -> JsResult<JsObject> {
    this.as_object().filter(|o| o.is::<BlobData>()).ok_or_else(illegal_invocation)
}

fn blob_size(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    let object = this_blob(this)?;
    let blob = object.downcast_ref::<BlobData>().ok_or_else(illegal_invocation)?;
    Ok(((blob.end - blob.start) as f64).into())
}

fn blob_type(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    let object = this_blob(this)?;
    let blob = object.downcast_ref::<BlobData>().ok_or_else(illegal_invocation)?;
    Ok(js_str(&blob.mime))
}

/// A `[Clamp] long long` argument of `slice()` as an offset into a blob of
/// `size` bytes: negative counts from the end; `default` when not given.
fn relative_offset(value: Option<&JsValue>, size: f64, default: f64, context: &mut Context) -> JsResult<f64> {
    let Some(value) = value.filter(|v| !v.is_undefined()) else { return Ok(default) };
    let number = value.to_number(context)?;
    const LIMIT: f64 = 9_223_372_036_854_775_807.0;
    let number = if number.is_nan() { 0.0 } else { number.clamp(-LIMIT, LIMIT).round_ties_even() };
    Ok(if number < 0.0 { (size + number).max(0.0) } else { number.min(size) })
}

/// `slice(start, end, contentType)`: a new `Blob` over the same bytes.
fn blob_slice(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let object = this_blob(this)?;
    let (bytes, start, end) = {
        let blob = object.downcast_ref::<BlobData>().ok_or_else(illegal_invocation)?;
        (blob.bytes.clone(), blob.start, blob.end)
    };
    let size = (end - start) as f64;
    let from = relative_offset(args.first(), size, 0.0, context)?;
    let to = relative_offset(args.get(1), size, size, context)?;
    let mime = match args.get(2).filter(|v| !v.is_undefined()) {
        Some(v) => normalize_type(&v.to_string(context)?.to_std_string_lossy()),
        None => String::new(),
    };
    let span = (to - from).max(0.0) as usize;
    let start = start + from as usize;
    let proto = prototype_of::<BlobData>(context)?;
    Ok(JsObject::from_proto_and_data(
        proto,
        BlobData {
            bytes,
            start,
            end: start + span,
            mime,
            file: None,
        },
    )
    .into())
}

/// `text()` (0), `arrayBuffer()` (1) and `bytes()` (2): a promise for the
/// bytes in that form; a wrong receiver rejects.
fn blob_read(this: &JsValue, _: &[JsValue], how: &u8, context: &mut Context) -> JsResult<JsValue> {
    let (promise, resolvers) = JsPromise::new_pending(context);
    let bytes = this.as_object().and_then(|o| o.downcast_ref::<BlobData>().map(|b| b.span().to_vec()));
    let result = match bytes {
        None => Err(illegal_invocation()),
        Some(bytes) => match *how {
            0 => Ok(js_str(&crate::fetch::utf8_decode(&bytes))),
            1 => crate::fetch::array_buffer(&bytes, context),
            _ => JsUint8Array::from_iter(bytes.iter().copied(), context).map(JsValue::from),
        },
    };
    crate::fetch::settle(&resolvers, result, context)?;
    Ok(promise.into())
}

fn file_get(this: &JsValue, _: &[JsValue], which: &u8, _: &mut Context) -> JsResult<JsValue> {
    let object = this_blob(this)?;
    let blob = object.downcast_ref::<BlobData>().ok_or_else(illegal_invocation)?;
    let file = blob.file.as_ref().ok_or_else(illegal_invocation)?;
    Ok(match *which {
        0 => js_str(&file.name),
        1 => (file.last_modified as f64).into(),
        _ => js_str(""),
    })
}

pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    context.register_global_class::<BlobData>()?;
    context.register_global_class::<FileClass>()?;
    crate::dom::inherit::<FileClass, BlobData>(context)?;
    let blob = prototype_of::<BlobData>(context)?;
    let file = prototype_of::<FileClass>(context)?;
    crate::elements::tag(&blob, "Blob", context)?;
    crate::elements::tag(&file, "File", context)?;
    // The operations, enumerable as WebIDL has them.
    for (name, length, f) in [
        ("slice", 0, NativeFunction::from_fn_ptr(blob_slice)),
        ("text", 0, NativeFunction::from_copy_closure_with_captures(blob_read, 0u8)),
        ("arrayBuffer", 0, NativeFunction::from_copy_closure_with_captures(blob_read, 1u8)),
        ("bytes", 0, NativeFunction::from_copy_closure_with_captures(blob_read, 2u8)),
    ] {
        let function = FunctionObjectBuilder::new(context.realm(), f).name(JsString::from(name)).length(length).build();
        blob.define_property_or_throw(
            JsString::from(name),
            PropertyDescriptor::builder().value(function).writable(true).enumerable(true).configurable(true),
            context,
        )?;
    }
    // The sequence conversion (WebIDL's "create a sequence from an
    // iterable"), made from source once with what it uses captured: the
    // iteration protocol step by step, each value handed to `convert` as
    // it comes. Not `for…of`: that would call the iterator's `return`
    // when a conversion throws, which the conversion does not.
    let parts = context.eval(Source::from_bytes(
        b"(function () {\
            const iterator = Symbol.iterator, apply = Reflect.apply, TE = TypeError;\
            const isObject = v => v !== null && (typeof v === 'object' || typeof v === 'function');\
            return function (sequence, convert, what) {\
                const method = sequence[iterator];\
                if (method === undefined || method === null) { throw new TE(what + ': The provided value cannot be converted to a sequence.'); }\
                const it = apply(method, sequence, []);\
                if (!isObject(it)) { throw new TE(what + ': The iterator is not an object.'); }\
                const next = it.next;\
                for (;;) {\
                    const step = apply(next, it, []);\
                    if (!isObject(step)) { throw new TE(what + ': The iterator result is not an object.'); }\
                    if (step.done) { return; }\
                    convert(step.value);\
                }\
            };\
        })()",
    ))?;
    let Some(parts) = parts.as_object() else {
        return Err(JsNativeError::error().with_message("Blob helpers").into());
    };
    let convert = FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(convert_part)).build();
    context.insert_data(BlobHelpers {
        parts,
        convert: convert.into(),
        stack: Rc::default(),
    });
    Ok(())
}
