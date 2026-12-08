//! `Array.prototype.sort` and `toSorted`, and the typed arrays' two, in
//! place of the engine's.
//!
//! The engine sorts with Rust's `sort_by` and the page's comparator.
//! Rust's sort panics when it notices that a comparator is not a total
//! order, and a page's comparator often is not (one that returns a
//! boolean, a random shuffle, a `toString` with side effects), so the
//! engine's four methods can take the tab down. These follow ECMAScript's
//! steps (Array.prototype.sort, SortIndexedProperties,
//! CompareArrayElements, Array.prototype.toSorted,
//! %TypedArray%.prototype.sort and toSorted, CompareTypedArrayElements)
//! with a merge sort of our own that takes whatever the comparator says:
//! stable for a consistent comparator, some permutation for any other.

use std::cmp::Ordering;

use boa_engine::object::builtins::{JsArray, JsFunction};
use boa_engine::object::FunctionObjectBuilder;
use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsArgs, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, js_string};
use boa_gc::{Finalize, Trace};

/// A stable merge sort whose comparison may fail. `after(a, b)` says
/// whether `a` must come after `b`; `a` is always the earlier of the
/// two. A failure stops the sort and is returned.
fn merge_sort<T: Clone>(items: &mut Vec<T>, after: &mut dyn FnMut(&T, &T) -> JsResult<bool>) -> JsResult<()> {
    let len = items.len();
    let mut buffer: Vec<T> = Vec::with_capacity(len);
    let mut width = 1;
    while width < len {
        buffer.clear();
        let mut start = 0;
        while start < len {
            let middle = (start + width).min(len);
            let end = (start + 2 * width).min(len);
            // Two runs already in order need no merging.
            if middle == end || !after(&items[middle - 1], &items[middle])? {
                buffer.extend_from_slice(&items[start..end]);
            } else {
                let (mut left, mut right) = (start, middle);
                while left < middle && right < end {
                    if after(&items[left], &items[right])? {
                        buffer.push(items[right].clone());
                        right += 1;
                    } else {
                        buffer.push(items[left].clone());
                        left += 1;
                    }
                }
                buffer.extend_from_slice(&items[left..middle]);
                buffer.extend_from_slice(&items[right..end]);
            }
            start = end;
        }
        std::mem::swap(items, &mut buffer);
        width *= 2;
    }
    Ok(())
}

/// The comparator argument: a function, or none. Anything else throws.
fn comparator(args: &[JsValue]) -> JsResult<Option<JsFunction>> {
    let value = args.get_or_undefined(0);
    if value.is_undefined() {
        return Ok(None);
    }
    value
        .as_object()
        .and_then(|o| JsFunction::from_object(o.clone()))
        .map(Some)
        .ok_or_else(|| JsNativeError::typ().with_message("The comparison function must be either a function or undefined").into())
}

/// The comparator's answer for `x` and `y`: whether it is above zero.
fn called_after(function: &JsFunction, x: &JsValue, y: &JsValue, context: &mut Context) -> JsResult<bool> {
    let result = function.call(&JsValue::undefined(), &[x.clone(), y.clone()], context)?.to_number(context)?;
    // NaN counts as zero.
    Ok(result > 0.0)
}

/// An array element with its string, when making the string runs no
/// script (a primitive that is not a symbol).
#[derive(Clone)]
struct Element {
    value: JsValue,
    text: Option<JsString>,
}

fn element_text(element: &Element, context: &mut Context) -> JsResult<JsString> {
    match &element.text {
        Some(text) => Ok(text.clone()),
        None => element.value.to_string(context),
    }
}

/// Whether `x` is less than `y` by UTF-16 code units.
fn code_units(x: &JsString, y: &JsString) -> Ordering {
    x.iter().cmp(y.iter())
}

/// SortIndexedProperties for an array-like, with CompareArrayElements:
/// the sorted values, the `undefined` ones last.
fn sorted_elements(values: Vec<JsValue>, comparator: Option<&JsFunction>, context: &mut Context) -> JsResult<Vec<JsValue>> {
    // `undefined` sorts after everything, with no call.
    let total = values.len();
    let defined: Vec<JsValue> = values.into_iter().filter(|v| !v.is_undefined()).collect();
    let mut sorted = match comparator {
        Some(function) => {
            let mut items = defined;
            merge_sort(&mut items, &mut |x, y| called_after(function, x, y, context))?;
            items
        }
        None => {
            let mut items = Vec::with_capacity(defined.len());
            for value in defined {
                let text = if value.is_object() || value.is_symbol() { None } else { Some(value.to_string(context)?) };
                items.push(Element { value, text });
            }
            merge_sort(&mut items, &mut |x, y| {
                let x = element_text(x, context)?;
                let y = element_text(y, context)?;
                Ok(code_units(&x, &y) == Ordering::Greater)
            })?;
            items.into_iter().map(|e| e.value).collect()
        }
    };
    sorted.resize(total, JsValue::undefined());
    Ok(sorted)
}

fn length_of(object: &JsObject, context: &mut Context) -> JsResult<u64> {
    object.get(js_string!("length"), context)?.to_length(context)
}

fn array_sort(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let comparator = comparator(args)?;
    let object = this.to_object(context)?;
    let length = length_of(&object, context)?;
    let mut values = Vec::new();
    for k in 0..length {
        if object.has_property(k, context)? {
            values.push(object.get(k, context)?);
        }
    }
    let sorted = sorted_elements(values, comparator.as_ref(), context)?;
    let mut j: u64 = 0;
    for value in sorted {
        object.set(j, value, true, context)?;
        j += 1;
    }
    // The holes that were skipped stay holes, at the end.
    while j < length {
        object.delete_property_or_throw(j, context)?;
        j += 1;
    }
    Ok(object.into())
}

fn array_to_sorted(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let comparator = comparator(args)?;
    let object = this.to_object(context)?;
    let length = length_of(&object, context)?;
    if length > u64::from(u32::MAX) {
        return Err(JsNativeError::range().with_message("Invalid array length").into());
    }
    let mut values = Vec::new();
    for k in 0..length {
        values.push(object.get(k, context)?);
    }
    let sorted = sorted_elements(values, comparator.as_ref(), context)?;
    Ok(JsArray::from_iter(sorted, context).into())
}

/// The engine's own typed array pieces, taken before any script runs:
/// `at` (which validates its receiver as the sort must), the `length`
/// and `@@toStringTag` getters, and the constructors by name.
#[derive(Trace, Finalize)]
struct TypedIntrinsics {
    at: JsValue,
    length: JsValue,
    tag: JsValue,
    constructors: Vec<(JsString, JsValue)>,
}

/// ValidateTypedArray, then the length.
fn typed_length(this: &JsValue, intrinsics: &TypedIntrinsics, context: &mut Context) -> JsResult<u64> {
    let call = |function: &JsValue, args: &[JsValue], context: &mut Context| -> JsResult<JsValue> {
        let function = function.as_callable().ok_or_else(|| JsNativeError::typ().with_message("not a typed array"))?;
        function.call(this, args, context)
    };
    // Throws for anything but a typed array that is attached and in
    // bounds; has no other effect.
    call(&intrinsics.at, &[JsValue::from(0)], context)?;
    call(&intrinsics.length, &[], context)?.to_length(context)
}

/// CompareTypedArrayElements with no comparator, as an order: numbers
/// ascending with -0 before +0 and NaN last; BigInts ascending.
fn typed_order(x: &JsValue, y: &JsValue) -> Ordering {
    if let (Some(x), Some(y)) = (x.as_bigint(), y.as_bigint()) {
        return x.partial_cmp(&y).unwrap_or(Ordering::Equal);
    }
    let (x, y) = (x.as_number().unwrap_or(f64::NAN), y.as_number().unwrap_or(f64::NAN));
    match (x.is_nan(), y.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => x.partial_cmp(&y).unwrap_or(Ordering::Equal).then_with(|| y.is_sign_negative().cmp(&x.is_sign_negative())),
    }
}

/// The typed array's elements, read before any script runs, sorted.
fn typed_sorted(object: &JsObject, length: u64, comparator: Option<&JsFunction>, context: &mut Context) -> JsResult<Vec<JsValue>> {
    let mut values = Vec::new();
    for k in 0..length {
        values.push(object.get(k, context)?);
    }
    match comparator {
        Some(function) => merge_sort(&mut values, &mut |x, y| called_after(function, x, y, context))?,
        // A total order, with no script: the standard sort is safe.
        None => values.sort_by(typed_order),
    }
    Ok(values)
}

fn typed_sort(this: &JsValue, args: &[JsValue], intrinsics: &TypedIntrinsics, context: &mut Context) -> JsResult<JsValue> {
    let comparator = comparator(args)?;
    let length = typed_length(this, intrinsics, context)?;
    let Some(object) = this.as_object() else { return Ok(this.clone()) };
    let sorted = typed_sorted(&object, length, comparator.as_ref(), context)?;
    // The comparator may have shrunk or detached the buffer: a write
    // out of bounds does nothing.
    for (j, value) in sorted.into_iter().enumerate() {
        object.set(j, value, true, context)?;
    }
    Ok(this.clone())
}

fn typed_to_sorted(this: &JsValue, args: &[JsValue], intrinsics: &TypedIntrinsics, context: &mut Context) -> JsResult<JsValue> {
    let comparator = comparator(args)?;
    let length = typed_length(this, intrinsics, context)?;
    let Some(object) = this.as_object() else { return Ok(this.clone()) };
    // TypedArrayCreateSameType: the intrinsic constructor of the
    // receiver's kind, whatever its `constructor` property says.
    let name = intrinsics
        .tag
        .as_callable()
        .map(|tag| tag.call(this, &[], context))
        .transpose()?
        .and_then(|v| v.as_string());
    let constructor = name
        .and_then(|name| intrinsics.constructors.iter().find(|(n, _)| *n == name).map(|(_, c)| c.clone()))
        .and_then(|c| c.as_constructor())
        .ok_or_else(|| JsNativeError::typ().with_message("not a typed array"))?;
    let result = constructor.construct(&[JsValue::from(length as f64)], None, context)?;
    let sorted = typed_sorted(&object, length, comparator.as_ref(), context)?;
    for (j, value) in sorted.into_iter().enumerate() {
        result.set(j, value, true, context)?;
    }
    Ok(result.into())
}

/// Put `function` on `target` as a method: writable, configurable, not
/// enumerable, as the built-in it replaces.
fn define_method(target: &JsObject, name: &str, function: NativeFunction, context: &mut Context) -> JsResult<()> {
    let name = JsString::from(name);
    let function = FunctionObjectBuilder::new(context.realm(), function).name(name.clone()).length(1).constructor(false).build();
    target.define_property_or_throw(
        name,
        PropertyDescriptor::builder().value(function).writable(true).enumerable(false).configurable(true),
        context,
    )?;
    Ok(())
}

pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    let array = context.intrinsics().constructors().array().prototype();
    define_method(&array, "sort", NativeFunction::from_fn_ptr(array_sort), context)?;
    define_method(&array, "toSorted", NativeFunction::from_fn_ptr(array_to_sorted), context)?;

    let typed = context.intrinsics().constructors().typed_array().prototype();
    // The two getters, read before any page script runs.
    let getters = context.eval(boa_engine::Source::from_bytes(
        b"(function () { var p = Object.getPrototypeOf(Int8Array.prototype); \
          return [Object.getOwnPropertyDescriptor(p, 'length').get, Object.getOwnPropertyDescriptor(p, Symbol.toStringTag).get]; })()",
    ))?;
    let getters = getters.to_object(context)?;
    let global = context.global_object();
    let mut constructors = Vec::new();
    for name in [
        "Int8Array",
        "Uint8Array",
        "Uint8ClampedArray",
        "Int16Array",
        "Uint16Array",
        "Int32Array",
        "Uint32Array",
        "Float16Array",
        "Float32Array",
        "Float64Array",
        "BigInt64Array",
        "BigUint64Array",
    ] {
        let name = JsString::from(name);
        let constructor = global.get(name.clone(), context)?;
        if constructor.is_object() {
            constructors.push((name, constructor));
        }
    }
    let at = typed.get(js_string!("at"), context)?;
    let length = getters.get(0, context)?;
    let tag = getters.get(1, context)?;
    for name in ["sort", "toSorted"] {
        let intrinsics = TypedIntrinsics {
            at: at.clone(),
            length: length.clone(),
            tag: tag.clone(),
            constructors: constructors.clone(),
        };
        let function = if name == "sort" {
            NativeFunction::from_copy_closure_with_captures(|this, args, intrinsics: &TypedIntrinsics, context| typed_sort(this, args, intrinsics, context), intrinsics)
        } else {
            NativeFunction::from_copy_closure_with_captures(|this, args, intrinsics: &TypedIntrinsics, context| typed_to_sorted(this, args, intrinsics, context), intrinsics)
        };
        define_method(&typed, name, function, context)?;
    }
    Ok(())
}
