//! The CSSOM's style sheet objects (roadmap 19b): `CSSStyleSheet`, the
//! `CSSRule` family, `CSSRuleList`, `MediaList`, `StyleSheetList`,
//! `document.styleSheets`, `document.adoptedStyleSheets`, and the `sheet`
//! of a `<link>` or `<style>`.
//!
//! The sheets themselves are the document's (`browser_style::SheetList`,
//! lent with the view): a sheet object stands for one slot of that list.
//! The first time a script asks for a sheet's rules they become a tree of
//! nodes here, each `[payload, kind, children, …]`: the payload is the
//! rule's own data (a `browser_style::Rule` without its child rules), the
//! children are nodes again. The interface objects are written in script
//! over a few native functions (as `members.rs` does); what they change
//! is written back to the slot before styles are next computed (`flush`),
//! so the cascade reads the rules a script left.

use std::cell::RefCell;
use std::sync::Arc;

use boa_engine::object::FunctionObjectBuilder;
use boa_engine::object::builtins::JsArray;
use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsArgs, JsData, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, Source, js_string};
use boa_gc::{Finalize, Trace};
use browser_style::media::MediaQueryList;
use browser_style::preludes::{container_parts, namespace_parts, scope_parts};
use browser_style::tokens::{Form, normalize};
use browser_style::{
    AtBody, AtRule, Declaration, KeyframesRule, LayerRule, Origin, Rule, SheetList, Stylesheet, SupportsRule, at_descriptor,
    keyframe_text, parse_descriptors, parse_keyframe_rule, parse_keyframe_selector, parse_rule, resolve_declaration_urls,
    selector_text,
};
use url::Url;

use crate::dom::{Dom, dom, node_id_of, wrap};
use crate::js_str;

/// The CSSOM's state in the document's bindings.
#[derive(Default)]
pub(crate) struct CssState {
    /// The sheets when no view is lent (nothing is laid out then, but a
    /// script still sees its document's sheets).
    own: SheetList,
    /// Sheets whose rules a script changed since they were last written
    /// back: the slot and the root list of its rule nodes.
    dirty: Vec<(u64, JsObject)>,
    /// The arena generation the sheet list was last brought in step with
    /// the document at; none after the document or view was lent anew.
    pub(crate) synced: Option<u64>,
    /// `new CSSStyleSheet(options)`, in script.
    construct: Option<JsObject>,
}

/// A rule's own data: the rule without its child rules (a grouping rule's
/// children are the nodes under its node).
#[derive(Debug, Trace, Finalize, JsData)]
pub(crate) struct RulePayload {
    #[unsafe_ignore_trace]
    rule: RefCell<Rule>,
    /// The URL its `url()`s resolve against: its sheet's.
    #[unsafe_ignore_trace]
    base: Option<Url>,
}

/// The declarations of an at-rule that holds declarations (`@page`).
fn at_declarations(rule: &mut Rule) -> Option<&mut Vec<Declaration>> {
    match rule {
        Rule::At(a) => match &mut a.body {
            AtBody::Declarations(d) => Some(d),
            _ => None,
        },
        _ => None,
    }
}

/// The descriptors of an at-rule that holds descriptors.
fn at_descriptors(rule: &mut Rule) -> Option<&mut Vec<(Arc<str>, Arc<str>)>> {
    match rule {
        Rule::At(a) => match &mut a.body {
            AtBody::Descriptors(d) => Some(d),
            _ => None,
        },
        _ => None,
    }
}

impl RulePayload {
    /// The declarations of a style rule, a keyframe or `@page`; none for
    /// a rule that holds descriptors or nothing.
    pub(crate) fn declarations(&self) -> Option<Vec<Declaration>> {
        match &mut *self.rule.borrow_mut() {
            Rule::Style(s) => Some(s.declarations.clone()),
            Rule::Keyframe(k) => Some(k.declarations.clone()),
            other => at_declarations(other).map(|d| d.clone()),
        }
    }

    pub(crate) fn is_keyframe(&self) -> bool {
        matches!(&*self.rule.borrow(), Rule::Keyframe(_))
    }

    /// Replace the declarations; their `url()`s resolve against the
    /// sheet's URL.
    pub(crate) fn set_declarations(&self, mut decls: Vec<Declaration>) {
        if let Some(base) = &self.base {
            resolve_declaration_urls(&mut decls, base);
        }
        match &mut *self.rule.borrow_mut() {
            Rule::Style(s) => s.declarations = decls,
            Rule::Keyframe(k) => k.declarations = decls,
            other => {
                if let Some(d) = at_declarations(other) {
                    *d = decls;
                }
            }
        }
    }

    /// The descriptors of `@font-face` and the at-rules that hold
    /// descriptors.
    pub(crate) fn descriptors(&self) -> Option<Vec<(Arc<str>, Arc<str>)>> {
        match &mut *self.rule.borrow_mut() {
            Rule::FontFace(f) => Some(f.descriptors.clone()),
            other => at_descriptors(other).map(|d| d.clone()),
        }
    }

    /// The at-rule's name when it holds descriptors.
    fn descriptor_rule(&self) -> Option<Arc<str>> {
        match &*self.rule.borrow() {
            Rule::FontFace(_) => Some(Arc::from("font-face")),
            Rule::At(a) if matches!(a.body, AtBody::Descriptors(_)) => Some(a.name.clone()),
            _ => None,
        }
    }

    /// Put `list` in place of the rule's descriptors. An `@font-face` is
    /// parsed again from them (a face needs its family and a source, and
    /// each value must be one the descriptor takes); `need`, when given,
    /// is a descriptor that must have survived that. Whether it was done.
    fn store_descriptors(&self, list: Vec<(Arc<str>, Arc<str>)>, need: Option<&str>) -> bool {
        let Some(at) = self.descriptor_rule() else { return false };
        if &*at != "font-face" {
            if let Some(d) = at_descriptors(&mut self.rule.borrow_mut()) {
                *d = list;
            }
            return true;
        }
        let body = list.iter().map(|(n, v)| format!("{n}: {v};")).collect::<Vec<_>>().join(" ");
        let Some(mut parsed) = parse_rule(&format!("@font-face {{ {body} }}"), self.base.as_ref(), None) else { return false };
        let kept = |rule: &mut Rule, name: &str| match rule {
            Rule::FontFace(f) => f.descriptors.iter().any(|(n, _)| &**n == name),
            other => at_descriptors(other).is_some_and(|d| d.iter().any(|(n, _)| &**n == name)),
        };
        if need.is_some_and(|n| !kept(&mut parsed, n)) {
            return false;
        }
        let mut rule = self.rule.borrow_mut();
        // What the face fetches keeps its sheet's referrer.
        if let (Rule::FontFace(new), Rule::FontFace(old)) = (&mut parsed, &*rule) {
            Arc::make_mut(new).referrer = old.referrer.clone();
        }
        *rule = parsed;
        true
    }

    /// Set one descriptor; false when the rule does not take it or the
    /// value is not one it takes.
    pub(crate) fn set_descriptor(&self, name: &str, value: &str) -> bool {
        let Some(at) = self.descriptor_rule() else { return false };
        if !at_descriptor(&at, name) {
            return false;
        }
        let value = if name == "unicode-range" { value.trim().to_owned() } else { normalize(value.trim(), Form::Value) };
        if value.is_empty() {
            return false;
        }
        let mut list = self.descriptors().unwrap_or_default();
        if list.iter().any(|(n, v)| &**n == name && **v == *value) {
            return false;
        }
        // A descriptor that is there is updated where it stands.
        match list.iter_mut().find(|(n, _)| &**n == name) {
            Some(entry) => entry.1 = Arc::from(value),
            None => list.push((Arc::from(name), Arc::from(value))),
        }
        self.store_descriptors(list, Some(name))
    }

    pub(crate) fn remove_descriptor(&self, name: &str) -> bool {
        let mut list = self.descriptors().unwrap_or_default();
        let before = list.len();
        list.retain(|(n, _)| &**n != name);
        list.len() != before && self.store_descriptors(list, None)
    }

    /// The `cssText` setter of a descriptor block.
    pub(crate) fn replace_descriptors(&self, css: &str) {
        let Some(at) = self.descriptor_rule() else { return };
        let mut list = parse_descriptors(css);
        list.retain(|(n, _)| at_descriptor(&at, n));
        self.store_descriptors(list, None);
    }
}

/// The sheets of the lent document: the view's, or the bindings' own
/// when no view is lent.
fn sheets_of(dom: &mut Dom) -> &mut SheetList {
    match dom.view.as_mut() {
        Some(view) => &mut view.sheets,
        None => &mut dom.css.own,
    }
}

/// `sheets_of`, brought in step with the document's elements first (once
/// per arena generation).
fn synced(dom: &mut Dom) -> &mut SheetList {
    if dom.css.synced != Some(dom.generation) {
        dom.css.synced = Some(dom.generation);
        let Dom { doc, view, css, .. } = dom;
        let sheets = match view.as_mut() {
            Some(view) => &mut view.sheets,
            None => &mut css.own,
        };
        sheets.sync(doc);
    }
    sheets_of(dom)
}

/// Something the cascade reads changed: styles are computed again.
fn invalidate(dom: &mut Dom) {
    sheets_of(dom).changed = true;
    if let Some(view) = dom.view.as_mut() {
        view.clean_generation = None;
    }
}

/// A link's `disabled` attribute went away (HTML §4.2.4: the link is
/// "explicitly enabled" from here on).
pub(crate) fn link_enabled(dom: &mut Dom, link: browser_dom::NodeId) {
    sheets_of(dom).note_enabled(link);
}

fn id_arg(args: &[JsValue], index: usize) -> u64 {
    args.get_or_undefined(index).as_number().map_or(0, |n| n as u64)
}

fn text_arg(args: &[JsValue], index: usize, context: &mut Context) -> JsResult<String> {
    Ok(args.get_or_undefined(index).to_string(context)?.to_std_string_escaped())
}

fn id_value(id: u64) -> JsValue {
    (id as f64).into()
}

fn payload_arg(args: &[JsValue], index: usize) -> JsResult<JsObject> {
    args.get_or_undefined(index)
        .as_object()
        .filter(|o| o.is::<RulePayload>())
        .ok_or_else(|| JsNativeError::typ().with_message("not a rule").into())
}

// ----- rules as nodes -----

/// Which interface a rule has (`KINDS` in the script below).
fn kind_of(rule: &Rule) -> u8 {
    match rule {
        Rule::Style(_) => 1,
        Rule::Media(..) => 2,
        Rule::Supports(_) => 3,
        Rule::Import(_) => 4,
        Rule::FontFace(_) => 5,
        Rule::Keyframes(_) => 6,
        Rule::Keyframe(_) => 7,
        Rule::Layer(l) if l.rules.is_some() => 8,
        Rule::Layer(_) => 9,
        Rule::At(a) => match &*a.name {
            "namespace" => 10,
            "container" => 11,
            "scope" => 12,
            "starting-style" => 13,
            "page" => 14,
            "property" => 15,
            "counter-style" => 16,
            "font-palette-values" => 17,
            "position-try" => 18,
            "view-transition" => 19,
            "font-face" => 5,
            _ => 0,
        },
    }
}

fn nodes_for(rules: &[Rule], base: Option<&Url>, context: &mut Context) -> JsResult<JsValue> {
    let mut nodes = Vec::with_capacity(rules.len());
    for rule in rules {
        nodes.push(node_for(rule, base, context)?);
    }
    Ok(JsArray::from_iter(nodes, context).into())
}

/// The node of `rule`: `[payload, kind, children]`, the children a list
/// of nodes for a rule that has a rule list, else null.
fn node_for(rule: &Rule, base: Option<&Url>, context: &mut Context) -> JsResult<JsValue> {
    let mut children: Option<JsValue> = None;
    let head = match rule {
        Rule::Media(q, inner) => {
            children = Some(nodes_for(inner, base, context)?);
            Rule::Media(q.clone(), Vec::new())
        }
        Rule::Supports(s) => {
            children = Some(nodes_for(&s.rules, base, context)?);
            Rule::Supports(SupportsRule {
                condition: s.condition.clone(),
                holds: s.holds,
                rules: Vec::new(),
            })
        }
        Rule::Layer(l) => {
            if let Some(inner) = &l.rules {
                children = Some(nodes_for(inner, base, context)?);
            }
            Rule::Layer(LayerRule {
                names: l.names.clone(),
                rules: l.rules.as_ref().map(|_| Vec::new()),
            })
        }
        Rule::Keyframes(k) => {
            let frames: Vec<Rule> = k.frames.iter().cloned().map(Rule::Keyframe).collect();
            children = Some(nodes_for(&frames, base, context)?);
            Rule::Keyframes(KeyframesRule {
                name: k.name.clone(),
                frames: Vec::new(),
            })
        }
        Rule::At(a) => match &a.body {
            AtBody::Rules(inner) => {
                children = Some(nodes_for(inner, base, context)?);
                Rule::At(Box::new(AtRule {
                    name: a.name.clone(),
                    prelude: a.prelude.clone(),
                    body: AtBody::Rules(Vec::new()),
                }))
            }
            // `CSSPageRule` is a grouping rule: its list is empty here.
            AtBody::Declarations(_) => {
                children = Some(JsArray::new(context)?.into());
                rule.clone()
            }
            _ => rule.clone(),
        },
        // `CSSStyleRule` is a grouping rule: its list is empty here.
        Rule::Style(_) => {
            children = Some(JsArray::new(context)?.into());
            rule.clone()
        }
        other => other.clone(),
    };
    let kind = kind_of(&head);
    let payload = JsObject::from_proto_and_data(
        Option::<JsObject>::None,
        RulePayload {
            rule: RefCell::new(head),
            base: base.cloned(),
        },
    );
    let parts = [payload.into(), JsValue::from(i32::from(kind)), children.unwrap_or(JsValue::null())];
    Ok(JsArray::from_iter(parts, context).into())
}

/// The rules a list of nodes stands for, as the cascade reads them.
fn rules_from(nodes: &JsObject, context: &mut Context) -> JsResult<Vec<Rule>> {
    let count = nodes.get(js_string!("length"), context)?.to_u32(context)?;
    let mut rules = Vec::with_capacity(count as usize);
    for at in 0..count {
        let Some(node) = nodes.get(at, context)?.as_object() else { continue };
        let Some(payload) = node.get(0u32, context)?.as_object() else { continue };
        let Some(mut rule) = payload.downcast_ref::<RulePayload>().map(|p| p.rule.borrow().clone()) else { continue };
        if let Some(children) = node.get(2u32, context)?.as_object() {
            let inner = rules_from(&children, context)?;
            match &mut rule {
                Rule::Keyframes(k) => {
                    k.frames = inner
                        .into_iter()
                        .filter_map(|r| match r {
                            Rule::Keyframe(f) => Some(f),
                            _ => None,
                        })
                        .collect();
                }
                other => {
                    if let Some(list) = other.children_mut() {
                        *list = inner;
                    }
                }
            }
        }
        rules.push(rule);
    }
    Ok(rules)
}

/// Write the rules scripts changed back to their sheets, so styles are
/// computed with them. Called before anything reads styles and when the
/// view goes back to the tab.
pub(crate) fn flush(context: &mut Context) -> JsResult<()> {
    let shared = dom(context)?;
    let dirty = std::mem::take(&mut shared.borrow_mut().css.dirty);
    for (id, root) in dirty {
        let rules = rules_from(&root, context)?;
        let mut dom = shared.borrow_mut();
        let sheets = sheets_of(&mut dom);
        let Some(slot) = sheets.slot(id) else { continue };
        let referrer = slot.sheet.as_ref().and_then(|s| s.referrer.clone());
        let before = sheets.changed;
        sheets.changed = false;
        sheets.set_sheet(id, Arc::new(Stylesheet::from_rules(rules, referrer)));
        let changed = sheets.changed;
        sheets.changed |= before;
        if changed && let Some(view) = dom.view.as_mut() {
            view.clean_generation = None;
        }
    }
    Ok(())
}

// ----- the native functions the script below is written over -----

/// `sheetOf(element)`: the id of the element's sheet, or null.
fn sheet_of(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(node) = node_id_of(args.get_or_undefined(0), context)? else { return Ok(JsValue::null()) };
    let shared = dom(context)?;
    let mut dom = shared.borrow_mut();
    let sheets = synced(&mut dom);
    // A link has its sheet once it is loaded.
    let id = sheets.sheet_of(node).filter(|id| sheets.slot(*id).is_some_and(|s| s.sheet.is_some()));
    Ok(id.map_or(JsValue::null(), id_value))
}

/// `list()`: the ids of the document's sheets, in tree order.
fn list(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ids = {
        let shared = dom(context)?;
        let mut dom = shared.borrow_mut();
        let sheets = synced(&mut dom);
        let mut ids = sheets.top_level();
        ids.retain(|id| sheets.slot(*id).is_some_and(|s| s.sheet.is_some()));
        ids
    };
    Ok(JsArray::from_iter(ids.into_iter().map(id_value), context).into())
}

/// `slot(id)`: null when the sheet is no longer the document's, else
/// `[ownerNode, href, title, media, disabled, parent, loaded, clean,
/// constructed]`.
fn slot(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, 0);
    let found = {
        let shared = dom(context)?;
        let mut dom = shared.borrow_mut();
        let sheets = synced(&mut dom);
        let constructed = sheets.constructed.contains_key(&id);
        sheets.slot(id).map(|s| {
            let owner = (!constructed && s.parent.is_none()).then_some(s.source);
            let href = if s.inline || constructed { None } else { s.url.as_ref().map(|u| u.to_string()) };
            let title = (!s.title.is_empty()).then(|| s.title.clone());
            (owner, href, title, s.media.texts().to_vec(), s.disabled, s.parent, s.sheet.is_some(), s.clean, constructed)
        })
    };
    let Some((owner, href, title, media, disabled, parent, loaded, clean, constructed)) = found else { return Ok(JsValue::null()) };
    let owner = match owner {
        Some(node) => wrap(node, context)?,
        None => JsValue::null(),
    };
    let media: JsValue = JsArray::from_iter(media.iter().map(|m| js_str(m)), context).into();
    let parts = [
        owner,
        href.map_or(JsValue::null(), |h| js_str(&h)),
        title.map_or(JsValue::null(), |t| js_str(&t)),
        media,
        disabled.into(),
        parent.map_or(JsValue::null(), id_value),
        loaded.into(),
        clean.into(),
        constructed.into(),
    ];
    Ok(JsArray::from_iter(parts, context).into())
}

/// `setDisabled(id, flag)`.
fn set_disabled(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (id, flag) = (id_arg(args, 0), args.get_or_undefined(1).to_boolean());
    let shared = dom(context)?;
    let mut dom = shared.borrow_mut();
    let mut changed = false;
    if let Some(slot) = sheets_of(&mut dom).slot_mut(id)
        && slot.disabled != flag
    {
        slot.disabled = flag;
        changed = true;
    }
    if changed {
        invalidate(&mut dom);
    }
    Ok(JsValue::undefined())
}

/// `setMedia(id, text)`: the sheet's media list becomes `text`.
fn set_media(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, 0);
    let text = text_arg(args, 1, context)?;
    let shared = dom(context)?;
    let mut dom = shared.borrow_mut();
    if let Some(slot) = sheets_of(&mut dom).slot_mut(id) {
        slot.media = MediaQueryList::parse_str(&text);
        invalidate(&mut dom);
    }
    Ok(JsValue::undefined())
}

/// The URL a sheet's rules resolve against, and its referrer.
fn sheet_base(id: u64, context: &mut Context) -> JsResult<(Option<Url>, Option<Arc<browser_ipc_types::RequestReferrer>>)> {
    let shared = dom(context)?;
    let mut dom = shared.borrow_mut();
    Ok(sheets_of(&mut dom)
        .slot(id)
        .map(|s| (s.url.clone(), s.sheet.as_ref().and_then(|sheet| sheet.referrer.clone())))
        .unwrap_or_default())
}

/// `rules(id)`: the sheet's rules as nodes; null while it is not loaded.
fn rules(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, 0);
    let found = {
        let shared = dom(context)?;
        let mut dom = shared.borrow_mut();
        sheets_of(&mut dom).slot(id).and_then(|s| s.sheet.clone().map(|sheet| (sheet, s.url.clone())))
    };
    match found {
        Some((sheet, base)) => nodes_for(&sheet.rules, base.as_ref(), context),
        None => Ok(JsValue::null()),
    }
}

/// `commit(id, nodes)`: the sheet's rules are now what `nodes` holds.
fn commit(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, 0);
    let Some(root) = args.get_or_undefined(1).as_object() else { return Ok(JsValue::undefined()) };
    let shared = dom(context)?;
    let mut dom = shared.borrow_mut();
    if !dom.css.dirty.iter().any(|(d, _)| *d == id) {
        dom.css.dirty.push((id, root));
    }
    Ok(JsValue::undefined())
}

/// `construct(media, disabled, baseURL)`: a constructed sheet's id; 0
/// when `baseURL` (given) is not a URL.
fn construct(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let media = text_arg(args, 0, context)?;
    let disabled = args.get_or_undefined(1).to_boolean();
    let given = match args.get_or_undefined(2) {
        v if v.is_undefined() => None,
        v => Some(v.to_string(context)?.to_std_string_escaped()),
    };
    let shared = dom(context)?;
    let mut dom = shared.borrow_mut();
    let document_base = dom.doc.base_url.clone().or_else(|| dom.doc.document_url().cloned());
    let base = match given {
        None => document_base,
        Some(text) => {
            let parsed = match &document_base {
                Some(base) => base.join(&text).ok(),
                None => Url::parse(&text).ok(),
            };
            if parsed.is_none() {
                return Ok(0.into());
            }
            parsed
        }
    };
    let id = sheets_of(&mut dom).construct(MediaQueryList::parse_str(&media), disabled, base);
    Ok(id_value(id))
}

/// `adopt(ids)`: the document's adopted sheets, in order.
fn adopt(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(given) = args.get_or_undefined(0).as_object() else { return Ok(JsValue::undefined()) };
    let count = given.get(js_string!("length"), context)?.to_u32(context)?;
    let mut ids = Vec::with_capacity(count as usize);
    for at in 0..count {
        if let Some(n) = given.get(at, context)?.as_number() {
            ids.push(n as u64);
        }
    }
    let shared = dom(context)?;
    let mut dom = shared.borrow_mut();
    let sheets = sheets_of(&mut dom);
    ids.retain(|id| sheets.constructed.contains_key(id));
    if sheets.adopted != ids {
        sheets.adopted = ids;
        invalidate(&mut dom);
    }
    Ok(JsValue::undefined())
}

/// `parseSheet(text, id)`: the rules of `text` as nodes, parsed as the
/// sheet `id`'s text would be.
fn parse_sheet(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = text_arg(args, 0, context)?;
    let (base, _) = sheet_base(id_arg(args, 1), context)?;
    let sheet = Stylesheet::parse_with_base(&text, Origin::Author, base.as_ref());
    nodes_for(&sheet.rules, base.as_ref(), context)
}

/// `parseRule(text, id)`: the node of the one rule `text` is, or null.
fn parse_rule_node(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = text_arg(args, 0, context)?;
    let (base, referrer) = sheet_base(id_arg(args, 1), context)?;
    match parse_rule(&text, base.as_ref(), referrer.as_ref()) {
        Some(rule) => node_for(&rule, base.as_ref(), context),
        None => Ok(JsValue::null()),
    }
}

/// `parseKeyframe(text)`: the node of the one keyframe `text` is, or
/// null.
fn parse_keyframe_node(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = text_arg(args, 0, context)?;
    match parse_keyframe_rule(&text) {
        Some(frame) => node_for(&Rule::Keyframe(frame), None, context),
        None => Ok(JsValue::null()),
    }
}

/// `keyText(text)`: a keyframe selector as it serializes, or null.
fn key_text(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = text_arg(args, 0, context)?;
    Ok(parse_keyframe_selector(&text).map_or(JsValue::null(), |offsets| js_str(&keyframe_text(&offsets))))
}

/// `mediaOne(text)`: CSSOM "parse a media query", serialized; null when
/// `text` is not one query.
fn media_one(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = text_arg(args, 0, context)?;
    Ok(MediaQueryList::parse_one(&text).map_or(JsValue::null(), |m| js_str(&m)))
}

/// `importSheet(parent, index)`: the id of the sheet the `index`th
/// import (of those whose conditions hold) of `parent` loads, or null.
fn import_sheet(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    flush(context)?;
    let (parent, index) = (id_arg(args, 0), id_arg(args, 1) as usize);
    let shared = dom(context)?;
    let mut dom = shared.borrow_mut();
    let sheets = sheets_of(&mut dom);
    // The import has its sheet once it is loaded.
    let id = sheets.import_child(parent, index).filter(|id| sheets.slot(*id).is_some_and(|s| s.sheet.is_some()));
    Ok(id.map_or(JsValue::null(), id_value))
}

fn strings(list: &[impl AsRef<str>], context: &mut Context) -> JsValue {
    JsArray::from_iter(list.iter().map(|s| js_str(s.as_ref())), context).into()
}

/// `get(payload, field)`: one fact of a rule.
fn field_get(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let payload = payload_arg(args, 0)?;
    let field = text_arg(args, 1, context)?;
    let Some(data) = payload.downcast_ref::<RulePayload>() else { return Ok(JsValue::undefined()) };
    if let Some(name) = field.strip_prefix("descriptor:") {
        let value = data
            .descriptors()
            .unwrap_or_default()
            .iter()
            .find(|(n, _)| &**n == name)
            .map(|(_, v)| v.to_string())
            .unwrap_or_default();
        return Ok(js_str(&value));
    }
    let optional = |v: Option<String>| v.map_or(JsValue::null(), |s| js_str(&s));
    let rule = data.rule.borrow().clone();
    drop(data);
    Ok(match (&rule, field.as_str()) {
        (Rule::Style(r), "selectorText") => js_str(&selector_text(&r.selectors)),
        (Rule::Media(q, _), "media" | "conditionText") => js_str(&q.text()),
        (Rule::Media(q, _), "mediaList") => strings(q.texts(), context),
        (Rule::Import(i), "media") => js_str(&i.media.text()),
        (Rule::Import(i), "mediaList") => strings(i.media.texts(), context),
        (Rule::Import(i), "href") => js_str(&i.href),
        (Rule::Import(i), "layerName") => optional(i.layer.as_ref().map(|l| l.to_string())),
        (Rule::Import(i), "supportsText") => optional(i.supports.as_ref().map(|s| s.to_string())),
        (Rule::Import(i), "supported") => i.supported.into(),
        (Rule::Supports(r), "conditionText") => js_str(&r.condition),
        (Rule::Layer(l), "name") => js_str(l.names.first().map_or("", |n| n)),
        (Rule::Layer(l), "nameList") => strings(&l.names, context),
        (Rule::Keyframes(k), "name") => js_str(&k.name),
        (Rule::Keyframe(k), "keyText") => js_str(&keyframe_text(&k.offsets)),
        (Rule::At(a), "name" | "selectorText" | "conditionText") => js_str(&a.prelude),
        (Rule::At(a), "prefix") => js_str(&namespace_parts(&a.prelude).0.unwrap_or_default()),
        (Rule::At(a), "namespaceURI") => js_str(&namespace_parts(&a.prelude).1),
        (Rule::At(a), "containerName") => js_str(&container_parts(&a.prelude).0),
        (Rule::At(a), "containerQuery") => js_str(&container_parts(&a.prelude).1),
        (Rule::At(a), "start") => optional(scope_parts(&a.prelude).0),
        (Rule::At(a), "end") => optional(scope_parts(&a.prelude).1),
        _ => JsValue::undefined(),
    })
}

/// `set(payload, field, value)`: change one fact of a rule; false when
/// `value` is not valid for it (nothing changes then).
fn field_set(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let payload = payload_arg(args, 0)?;
    let field = text_arg(args, 1, context)?;
    let value = text_arg(args, 2, context)?;
    let Some(data) = payload.downcast_ref::<RulePayload>() else { return Ok(false.into()) };
    if let Some(name) = field.strip_prefix("descriptor:") {
        return Ok(data.set_descriptor(name, &value).into());
    }
    let mut rule = data.rule.borrow_mut();
    let done = match (&mut *rule, field.as_str()) {
        (Rule::Style(r), "selectorText") => match browser_style::selector_impl::parse_selector_list(&value) {
            Some(selectors) => {
                r.selectors = selectors;
                true
            }
            None => false,
        },
        (Rule::Media(q, _), "media") => {
            **q = MediaQueryList::parse_str(&value);
            true
        }
        (Rule::Import(i), "media") => {
            i.media = MediaQueryList::parse_str(&value);
            true
        }
        (Rule::Keyframes(k), "name") => {
            k.name = Arc::from(value.as_str());
            true
        }
        (Rule::Keyframe(k), "keyText") => match parse_keyframe_selector(&value) {
            Some(offsets) => {
                k.offsets = offsets;
                true
            }
            None => false,
        },
        (Rule::At(a), "selectorText") if &*a.name == "page" => {
            a.prelude = Arc::from(normalize(value.trim(), Form::Value));
            true
        }
        // A counter style's name must still be one that can be defined.
        (Rule::At(a), "name") if &*a.name == "counter-style" => {
            match parse_rule(&format!("@counter-style {value} {{}}"), None, None) {
                Some(Rule::At(parsed)) => {
                    a.prelude = parsed.prelude.clone();
                    true
                }
                _ => false,
            }
        }
        _ => false,
    };
    Ok(done.into())
}

/// `text(payload, children)`: the rule's serialization, its child rules'
/// given.
fn rule_text(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let payload = payload_arg(args, 0)?;
    let mut children = Vec::new();
    if let Some(list) = args.get_or_undefined(1).as_object() {
        let count = list.get(js_string!("length"), context)?.to_u32(context)?;
        for at in 0..count {
            children.push(list.get(at, context)?.to_string(context)?.to_std_string_escaped());
        }
    }
    let Some(data) = payload.downcast_ref::<RulePayload>() else { return Ok(js_str("")) };
    let text = data.rule.borrow().text_with(&children);
    Ok(js_str(&text))
}

/// `style(payload, rule, changed)`: the rule's `CSSStyleDeclaration`.
fn rule_style(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let payload = payload_arg(args, 0)?;
    let owner = args.get_or_undefined(1).clone();
    let Some(changed) = args.get_or_undefined(2).as_object() else {
        return Err(JsNativeError::typ().with_message("not a function").into());
    };
    Ok(crate::cssom::rule_declaration(payload, owner, changed, context)?.into())
}

/// `new CSSStyleSheet(options)`: the script's constructor, called with
/// the new target.
fn sheet_constructor(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if this.is_undefined() {
        return Err(JsNativeError::typ()
            .with_message("Failed to construct 'CSSStyleSheet': Please use the 'new' operator, this DOM object constructor cannot be called as a function.")
            .into());
    }
    let Some(construct) = dom(context)?.borrow().css.construct.clone() else {
        return Err(JsNativeError::typ().with_message("Illegal constructor").into());
    };
    construct.call(this, args, context)
}

/// The interfaces, each under its parent.
const INTERFACES: &[(&str, &str)] = &[
    ("StyleSheet", ""),
    ("CSSStyleSheet", "StyleSheet"),
    ("StyleSheetList", ""),
    ("MediaList", ""),
    ("CSSRuleList", ""),
    ("CSSRule", ""),
    ("CSSGroupingRule", "CSSRule"),
    ("CSSConditionRule", "CSSGroupingRule"),
    ("CSSMediaRule", "CSSConditionRule"),
    ("CSSSupportsRule", "CSSConditionRule"),
    ("CSSContainerRule", "CSSConditionRule"),
    ("CSSStyleRule", "CSSGroupingRule"),
    ("CSSImportRule", "CSSRule"),
    ("CSSFontFaceRule", "CSSRule"),
    ("CSSKeyframesRule", "CSSRule"),
    ("CSSKeyframeRule", "CSSRule"),
    ("CSSLayerBlockRule", "CSSGroupingRule"),
    ("CSSLayerStatementRule", "CSSRule"),
    ("CSSNamespaceRule", "CSSRule"),
    ("CSSPageRule", "CSSGroupingRule"),
    ("CSSPropertyRule", "CSSRule"),
    ("CSSCounterStyleRule", "CSSRule"),
    ("CSSScopeRule", "CSSGroupingRule"),
    ("CSSStartingStyleRule", "CSSGroupingRule"),
    ("CSSFontPaletteValuesRule", "CSSRule"),
    ("CSSPositionTryRule", "CSSRule"),
    ("CSSViewTransitionRule", "CSSRule"),
];

/// `CSSRule`'s constants (CSSOM §6.4.1 and the specifications that added
/// to them).
const RULE_TYPES: &[(&str, i32)] = &[
    ("STYLE_RULE", 1),
    ("CHARSET_RULE", 2),
    ("IMPORT_RULE", 3),
    ("MEDIA_RULE", 4),
    ("FONT_FACE_RULE", 5),
    ("PAGE_RULE", 6),
    ("KEYFRAMES_RULE", 7),
    ("KEYFRAME_RULE", 8),
    ("MARGIN_RULE", 9),
    ("NAMESPACE_RULE", 10),
    ("COUNTER_STYLE_RULE", 11),
    ("SUPPORTS_RULE", 12),
    ("FONT_FEATURE_VALUES_RULE", 14),
];

/// The interface objects in script. `N` holds the native functions
/// above. A rule node is `[payload, kind, children, wrapper, parent node,
/// sheet state, rule list]`; a sheet's state is `{ id, rules, … }`.
const SCRIPTED: &str = r#"(function (N, document, DOMException, PromiseC) {
    const TE = TypeError, apply = Reflect.apply, create = Object.create, freeze = Object.freeze;
    const define = Reflect.defineProperty, ownKeys = Reflect.ownKeys, describe = Reflect.getOwnPropertyDescriptor;
    const rGet = Reflect.get, rSet = Reflect.set, rHas = Reflect.has, rDelete = Reflect.deleteProperty;
    const P = Proxy, WM = WeakMap, wmGet = WM.prototype.get, wmSet = WM.prototype.set, wmHas = WM.prototype.has;
    const M = Map, mapGet = M.prototype.get, mapSet = M.prototype.set;
    const A = Array.prototype, splice = A.splice, join = A.join, arrayValues = A.values, arrayFrom = Array.from, isArray = Array.isArray;
    const resolved = PromiseC.resolve, rejected = PromiseC.reject;
    const iterator = Symbol.iterator;
    const PAYLOAD = 0, KIND = 1, KIDS = 2, WRAPPER = 3, UP = 4, SHEET = 5, LIST = 6;
    const STYLE = 1, MEDIA = 2, SUPPORTS = 3, IMPORT = 4, FONT_FACE = 5, KEYFRAMES = 6, KEYFRAME = 7, LAYER_BLOCK = 8, LAYER_STATEMENT = 9;
    const NAMESPACE = 10, CONTAINER = 11, SCOPE = 12, STARTING_STYLE = 13, PAGE = 14, PROPERTY = 15, COUNTER_STYLE = 16;
    const FONT_PALETTE_VALUES = 17, POSITION_TRY = 18, VIEW_TRANSITION = 19;
    const KINDS = [null, 'CSSStyleRule', 'CSSMediaRule', 'CSSSupportsRule', 'CSSImportRule', 'CSSFontFaceRule', 'CSSKeyframesRule', 'CSSKeyframeRule',
        'CSSLayerBlockRule', 'CSSLayerStatementRule', 'CSSNamespaceRule', 'CSSContainerRule', 'CSSScopeRule', 'CSSStartingStyleRule', 'CSSPageRule',
        'CSSPropertyRule', 'CSSCounterStyleRule', 'CSSFontPaletteValuesRule', 'CSSPositionTryRule', 'CSSViewTransitionRule'];
    // The `type` of each kind (0 for the rules that came after the constants).
    const TYPES = [0, 1, 4, 12, 3, 5, 7, 8, 0, 0, 10, 0, 0, 0, 6, 0, 11, 0, 0, 0];
    const global = (0, eval)('this');
    const protos = [];
    for (let i = 1; i < KINDS.length; i++) protos[i] = global[KINDS[i]].prototype;
    const sheetProto = global.CSSStyleSheet.prototype, ruleListProto = global.CSSRuleList.prototype;
    const sheetListProto = global.StyleSheetList.prototype, mediaListProto = global.MediaList.prototype;

    const out = [];
    function accessor(iface, name, getter, setter) { out[out.length] = [iface, name, getter, setter === undefined ? null : setter, null, 0, true]; }
    function method(iface, name, length, f) { out[out.length] = [iface, name, null, null, f, length, true]; }
    function need(n, given, what) {
        if (given < n) throw new TE("Failed to execute " + what + ": " + n + " argument" + (n > 1 ? 's' : '') + " required, but only " + given + " present.");
    }
    function illegal() { return new TE('Illegal invocation'); }
    function toIndex(v) { v = +v; return v !== v ? 0 : v >>> 0; }

    // ----- lists with indices -----
    // An object of `proto` whose indices below `length()` are `item(i)`
    // (a legacy platform object with an indexed getter and no setter).
    const lists = new WM();
    function isIndex(k) {
        if (typeof k !== 'string') return -1;
        const n = +k;
        return (n >>> 0) === n && n !== 4294967295 && ('' + n) === k ? n : -1;
    }
    function indexed(proto, length, item) {
        const target = create(proto);
        const proxy = new P(target, {
            __proto__: null,
            get: function (t, k, r) { const i = isIndex(k); return i >= 0 && i < length() ? item(i) : rGet(t, k, r); },
            has: function (t, k) { const i = isIndex(k); return (i >= 0 && i < length()) || rHas(t, k); },
            ownKeys: function (t) {
                const n = length(), keys = [], own = ownKeys(t);
                for (let i = 0; i < n; i++) keys[i] = '' + i;
                for (let j = 0; j < own.length; j++) keys[keys.length] = own[j];
                return keys;
            },
            getOwnPropertyDescriptor: function (t, k) {
                const i = isIndex(k);
                if (i < 0) return describe(t, k);
                return i < length() ? { value: item(i), writable: false, enumerable: true, configurable: true } : undefined;
            },
            set: function (t, k, v, r) { return isIndex(k) >= 0 ? false : rSet(t, k, v, r); },
            defineProperty: function (t, k, d) { return isIndex(k) >= 0 ? false : define(t, k, d); },
            deleteProperty: function (t, k) { const i = isIndex(k); return i >= 0 ? !(i < length()) : rDelete(t, k); },
            preventExtensions: function () { return false; }
        });
        apply(wmSet, lists, [proxy, { length: length, item: item, proto: proto }]);
        return proxy;
    }
    function listOf(o, proto) {
        const l = o !== null && typeof o === 'object' ? apply(wmGet, lists, [o]) : undefined;
        if (l === undefined || l.proto !== proto) throw illegal();
        return l;
    }
    function listMembers(iface, proto) {
        accessor(iface, 'length', function () { return listOf(this, proto).length(); });
        method(iface, 'item', 1, function (index) {
            const l = listOf(this, proto);
            need(1, arguments.length, "'item' on '" + iface + "'");
            const i = toIndex(index);
            return i < l.length() ? l.item(i) : null;
        });
        define(proto, iterator, { value: arrayValues, writable: true, enumerable: false, configurable: true });
    }
    listMembers('CSSRuleList', ruleListProto);
    listMembers('StyleSheetList', sheetListProto);

    // ----- sheets -----
    const states = new WM();       // sheet object -> its state
    const byId = new M();          // slot id -> sheet object
    function stateOf(o, what) {
        const s = o !== null && typeof o === 'object' ? apply(wmGet, states, [o]) : undefined;
        if (s === undefined) throw illegal();
        return s;
    }
    // What the document says of the sheet now; the last known facts once
    // it is no longer the document's (no owner then).
    function info(state) {
        const now = N.slot(state.id);
        if (now !== null) { state.last = now; return now; }
        const last = state.last;
        return [null, last[1], last[2], last[3], last[4], null, last[6], last[7], last[8]];
    }
    function sheetFor(id, ownerRule) {
        let sheet = apply(mapGet, byId, [id]);
        if (sheet === undefined) {
            sheet = create(sheetProto);
            const first = N.slot(id);
            apply(wmSet, states, [sheet, { id: id, rules: null, list: null, media: null, ownerRule: ownerRule === undefined ? null : ownerRule,
                last: first === null ? [null, null, null, [], false, null, true, true, false] : first, locked: false, self: sheet }]);
            apply(mapSet, byId, [id, sheet]);
        }
        return sheet;
    }
    function link(nodes, parent, state) {
        for (let i = 0; i < nodes.length; i++) { nodes[i][UP] = parent; nodes[i][SHEET] = state; }
        return nodes;
    }
    // The sheet's rule nodes; an empty list (not kept) while it loads.
    function rulesOf(state) {
        if (state.rules === null) {
            const tree = N.rules(state.id);
            if (tree === null) return [];
            state.rules = link(tree, null, state);
        }
        return state.rules;
    }
    function readable(state, what) {
        if (!info(state)[7]) throw new DOMException("Failed to " + what + " 'CSSStyleSheet': Cannot access rules", 'SecurityError');
    }
    function unlocked(state, what) {
        if (state.locked) throw new DOMException("Failed to " + what + " 'CSSStyleSheet': Cannot modify a sheet while its rules are being replaced.", 'NotAllowedError');
    }
    // The rules changed: the sheet is styled with again.
    function touchSheet(state) { if (state !== null && state.rules !== null) N.commit(state.id, state.rules); }
    function topOf(node) { while (node[UP] !== null && node[UP] !== undefined) node = node[UP]; return node; }
    function sheetStateOf(node) { const s = topOf(node)[SHEET]; return s === undefined ? null : s; }
    function touch(node) { touchSheet(sheetStateOf(node)); }

    // ----- rules -----
    const nodes = new WM();        // rule object -> its node
    function wrapRule(node) {
        let w = node[WRAPPER];
        if (w === undefined) {
            if (node[KIND] === KEYFRAMES) {
                w = indexed(protos[KEYFRAMES], function () { return node[KIDS].length; }, function (i) { return wrapRule(childrenOf(node)[i]); });
            } else {
                w = create(protos[node[KIND]]);
            }
            node[WRAPPER] = w;
            apply(wmSet, nodes, [w, node]);
        }
        return w;
    }
    function childrenOf(node) {
        const kids = node[KIDS];
        if (kids.length > 0 && kids[0][UP] !== node) link(kids, node, undefined);
        return kids;
    }
    function nodeOf(o) {
        const n = o !== null && typeof o === 'object' ? apply(wmGet, nodes, [o]) : undefined;
        if (n === undefined) throw illegal();
        return n;
    }
    function nodeIs(o) {
        const n = nodeOf(o);
        for (let i = 1; i < arguments.length; i++) if (arguments[i] === n[KIND]) return n;
        throw illegal();
    }
    function groupOf(o) { const n = nodeOf(o); if (n[KIDS] === null || n[KIND] === KEYFRAMES) throw illegal(); return n; }
    function ruleList(owner, get) {
        return indexed(ruleListProto, function () { return get().length; }, function (i) { return wrapRule(get()[i]); });
    }
    function textOf(node) {
        const kids = node[KIDS];
        if (kids === null) return N.text(node[PAYLOAD]);
        const parts = [];
        for (let i = 0; i < kids.length; i++) parts[i] = textOf(kids[i]);
        return N.text(node[PAYLOAD], parts);
    }
    // Where a rule may stand among a sheet's rules: imports first, then
    // namespaces, then the rest; a layer statement anywhere.
    function rank(node) { const k = node[KIND]; return k === IMPORT ? 0 : k === NAMESPACE ? 1 : k === LAYER_STATEMENT ? -1 : 2; }
    function insertInto(list, parent, state, text, index, what, top, constructed) {
        if (index > list.length) throw new DOMException("Failed to execute 'insertRule' on '" + what + "': The index provided (" + index + ") is larger than the maximum index (" + list.length + ").", 'IndexSizeError');
        const node = N.parseRule(text, state === null ? 0 : state.id);
        if (node === null) throw new DOMException("Failed to execute 'insertRule' on '" + what + "': Failed to parse the rule '" + text + "'.", 'SyntaxError');
        const r = rank(node);
        if (top) {
            if (constructed && r === 0) throw new DOMException("Failed to execute 'insertRule' on '" + what + "': Can't insert @import rules into a constructed stylesheet.", 'SyntaxError');
            if (r >= 0) {
                for (let i = 0; i < index; i++) if (rank(list[i]) > r) throw new DOMException("Failed to execute 'insertRule' on '" + what + "': Failed to insert the rule.", 'HierarchyRequestError');
                for (let i = index; i < list.length; i++) { const o = rank(list[i]); if (o >= 0 && o < r) throw new DOMException("Failed to execute 'insertRule' on '" + what + "': Failed to insert the rule.", 'HierarchyRequestError'); }
            }
            if (r === 1) for (let i = 0; i < list.length; i++) if (rank(list[i]) === 2 || rank(list[i]) === -1) throw new DOMException("Failed to execute 'insertRule' on '" + what + "': Failed to insert the rule.", 'InvalidStateError');
        } else if (r === 0 || r === 1) {
            throw new DOMException("Failed to execute 'insertRule' on '" + what + "': Failed to insert the rule.", 'HierarchyRequestError');
        }
        node[UP] = parent; node[SHEET] = top ? state : undefined;
        apply(splice, list, [index, 0, node]);
        return index;
    }
    function deleteFrom(list, index, what, top) {
        if (index >= list.length) throw new DOMException("Failed to execute 'deleteRule' on '" + what + "': The index provided (" + index + ") is larger than the maximum index (" + (list.length - 1) + ").", 'IndexSizeError');
        const node = list[index];
        if (top && rank(node) === 1) for (let i = 0; i < list.length; i++) if (rank(list[i]) === 2 || rank(list[i]) === -1) throw new DOMException("Failed to execute 'deleteRule' on '" + what + "': Failed to delete the rule.", 'InvalidStateError');
        apply(splice, list, [index, 1]);
        node[UP] = null; node[SHEET] = null;
    }

    const R = 'CSSRule';
    accessor(R, 'cssText', function () { return textOf(nodeOf(this)); }, function (v) { nodeOf(this); });
    accessor(R, 'parentRule', function () { const up = nodeOf(this)[UP]; return up === null || up === undefined ? null : wrapRule(up); });
    accessor(R, 'parentStyleSheet', function () { const s = sheetStateOf(nodeOf(this)); return s === null ? null : s.self; });
    accessor(R, 'type', function () { return TYPES[nodeOf(this)[KIND]]; });

    const G = 'CSSGroupingRule';
    accessor(G, 'cssRules', function () {
        const node = groupOf(this);
        if (node[LIST] === undefined) node[LIST] = ruleList(this, function () { return childrenOf(node); });
        return node[LIST];
    });
    method(G, 'insertRule', 1, function (rule, index) {
        const node = groupOf(this);
        need(1, arguments.length, "'insertRule' on 'CSSGroupingRule'");
        const at = insertInto(childrenOf(node), node, sheetStateOf(node), '' + rule, index === undefined ? 0 : toIndex(index), 'CSSGroupingRule', false, false);
        touch(node);
        return at;
    });
    method(G, 'deleteRule', 1, function (index) {
        const node = groupOf(this);
        need(1, arguments.length, "'deleteRule' on 'CSSGroupingRule'");
        deleteFrom(childrenOf(node), toIndex(index), 'CSSGroupingRule', false);
        touch(node);
    });
    accessor('CSSConditionRule', 'conditionText', function () { return N.get(nodeIs(this, MEDIA, SUPPORTS, CONTAINER)[PAYLOAD], 'conditionText'); });

    // A rule's fact as a string attribute; `set` writes it (a value that
    // is not valid changes nothing).
    function fact(iface, name, kinds, field, settable) {
        const read = function () { return N.get(apply(nodeIs, null, [this].concat(kinds))[PAYLOAD], field); };
        accessor(iface, name, read, settable ? function (v) {
            const node = apply(nodeIs, null, [this].concat(kinds));
            if (N.set(node[PAYLOAD], field, '' + v)) touch(node);
        } : undefined);
    }
    // The rule's declarations.
    const styles = new WM();
    function styleOf(node) {
        const w = wrapRule(node);
        let s = apply(wmGet, styles, [w]);
        if (s === undefined) { s = N.style(node[PAYLOAD], w, function () { touch(node); }); apply(wmSet, styles, [w, s]); }
        return s;
    }
    function styleMember(iface, kinds, forwards) {
        accessor(iface, 'style', function () { return styleOf(apply(nodeIs, null, [this].concat(kinds))); },
            forwards ? function (v) { styleOf(apply(nodeIs, null, [this].concat(kinds))).cssText = v; } : undefined);
    }

    fact('CSSStyleRule', 'selectorText', [STYLE], 'selectorText', true);
    styleMember('CSSStyleRule', [STYLE], true);
    fact('CSSPageRule', 'selectorText', [PAGE], 'selectorText', true);
    styleMember('CSSPageRule', [PAGE], true);
    styleMember('CSSFontFaceRule', [FONT_FACE], false);
    styleMember('CSSPositionTryRule', [POSITION_TRY], false);
    fact('CSSPositionTryRule', 'name', [POSITION_TRY], 'name', false);
    fact('CSSContainerRule', 'containerName', [CONTAINER], 'containerName', false);
    fact('CSSContainerRule', 'containerQuery', [CONTAINER], 'containerQuery', false);
    fact('CSSLayerBlockRule', 'name', [LAYER_BLOCK], 'name', false);
    const nameLists = new WM();
    accessor('CSSLayerStatementRule', 'nameList', function () {
        const node = nodeIs(this, LAYER_STATEMENT);
        let l = apply(wmGet, nameLists, [this]);
        if (l === undefined) { l = freeze(N.get(node[PAYLOAD], 'nameList')); apply(wmSet, nameLists, [this, l]); }
        return l;
    });
    fact('CSSNamespaceRule', 'namespaceURI', [NAMESPACE], 'namespaceURI', false);
    fact('CSSNamespaceRule', 'prefix', [NAMESPACE], 'prefix', false);
    fact('CSSScopeRule', 'start', [SCOPE], 'start', false);
    fact('CSSScopeRule', 'end', [SCOPE], 'end', false);
    fact('CSSPropertyRule', 'name', [PROPERTY], 'name', false);
    function unquoted(text) {
        const n = text.length;
        return n >= 2 && text[0] === '"' && text[n - 1] === '"' ? JSON.parse(text) : text;
    }
    accessor('CSSPropertyRule', 'syntax', function () { return unquoted(N.get(nodeIs(this, PROPERTY)[PAYLOAD], 'descriptor:syntax')); });
    accessor('CSSPropertyRule', 'inherits', function () { return N.get(nodeIs(this, PROPERTY)[PAYLOAD], 'descriptor:inherits') === 'true'; });
    accessor('CSSPropertyRule', 'initialValue', function () {
        const v = N.get(nodeIs(this, PROPERTY)[PAYLOAD], 'descriptor:initial-value');
        return v === '' ? null : v;
    });
    fact('CSSCounterStyleRule', 'name', [COUNTER_STYLE], 'name', true);
    const counterParts = ['system', 'system', 'symbols', 'symbols', 'additiveSymbols', 'additive-symbols', 'negative', 'negative', 'prefix', 'prefix',
        'suffix', 'suffix', 'range', 'range', 'pad', 'pad', 'speakAs', 'speak-as', 'fallback', 'fallback'];
    for (let i = 0; i < counterParts.length; i += 2) fact('CSSCounterStyleRule', counterParts[i], [COUNTER_STYLE], 'descriptor:' + counterParts[i + 1], true);
    fact('CSSFontPaletteValuesRule', 'name', [FONT_PALETTE_VALUES], 'name', false);
    fact('CSSFontPaletteValuesRule', 'fontFamily', [FONT_PALETTE_VALUES], 'descriptor:font-family', false);
    fact('CSSFontPaletteValuesRule', 'basePalette', [FONT_PALETTE_VALUES], 'descriptor:base-palette', false);
    fact('CSSFontPaletteValuesRule', 'overrideColors', [FONT_PALETTE_VALUES], 'descriptor:override-colors', false);
    accessor('CSSViewTransitionRule', 'navigation', function () { return N.get(nodeIs(this, VIEW_TRANSITION)[PAYLOAD], 'descriptor:navigation'); });
    const typeLists = new WM();
    accessor('CSSViewTransitionRule', 'types', function () {
        const node = nodeIs(this, VIEW_TRANSITION);
        let l = apply(wmGet, typeLists, [this]);
        if (l === undefined) {
            const text = N.get(node[PAYLOAD], 'descriptor:types');
            l = freeze(text === '' || text === 'none' ? [] : text.split(' '));
            apply(wmSet, typeLists, [this, l]);
        }
        return l;
    });

    // ----- media lists -----
    const medias = new WM();       // MediaList -> { read(), write(text) }
    function mediaList(read, write) {
        const list = indexed(mediaListProto, function () { return read().length; }, function (i) { return read()[i]; });
        apply(wmSet, medias, [list, { read: read, write: write }]);
        return list;
    }
    function mediaOf(o) {
        const m = o !== null && typeof o === 'object' ? apply(wmGet, medias, [o]) : undefined;
        if (m === undefined) throw illegal();
        return m;
    }
    function mediaText(o) { return apply(join, mediaOf(o).read(), [', ']); }
    accessor('MediaList', 'mediaText', function () { return mediaText(this); }, function (v) { mediaOf(this).write(v === null ? '' : '' + v); });
    accessor('MediaList', 'length', function () { return mediaOf(this).read().length; });
    method('MediaList', 'item', 1, function (index) {
        const m = mediaOf(this);
        need(1, arguments.length, "'item' on 'MediaList'");
        const all = m.read(), i = toIndex(index);
        return i < all.length ? all[i] : null;
    });
    method('MediaList', 'appendMedium', 1, function (medium) {
        const m = mediaOf(this);
        need(1, arguments.length, "'appendMedium' on 'MediaList'");
        const one = N.mediaOne('' + medium);
        if (one === null) return;
        const all = m.read();
        for (let i = 0; i < all.length; i++) if (all[i] === one) return;
        all[all.length] = one;
        m.write(apply(join, all, [', ']));
    });
    method('MediaList', 'deleteMedium', 1, function (medium) {
        const m = mediaOf(this);
        need(1, arguments.length, "'deleteMedium' on 'MediaList'");
        const one = N.mediaOne('' + medium);
        if (one === null) return;
        const all = m.read(), kept = [];
        for (let i = 0; i < all.length; i++) if (all[i] !== one) kept[kept.length] = all[i];
        if (kept.length === all.length) throw new DOMException("Failed to execute 'deleteMedium' on 'MediaList': Failed to delete '" + medium + "'.", 'NotFoundError');
        m.write(apply(join, kept, [', ']));
    });
    method('MediaList', 'toString', 0, function () { return mediaText(this); });
    define(mediaListProto, iterator, { value: arrayValues, writable: true, enumerable: false, configurable: true });
    const ruleMedias = new WM();
    function ruleMedia(iface, kind) {
        accessor(iface, 'media', function () {
            const node = nodeIs(this, kind);
            let m = apply(wmGet, ruleMedias, [this]);
            if (m === undefined) {
                m = mediaList(function () { return N.get(node[PAYLOAD], 'mediaList'); }, function (text) { N.set(node[PAYLOAD], 'media', text); touch(node); });
                apply(wmSet, ruleMedias, [this, m]);
            }
            return m;
        }, function (v) { rGet(this, 'media').mediaText = v; });
    }
    ruleMedia('CSSMediaRule', MEDIA);
    ruleMedia('CSSImportRule', IMPORT);

    // ----- imports -----
    fact('CSSImportRule', 'href', [IMPORT], 'href', false);
    fact('CSSImportRule', 'layerName', [IMPORT], 'layerName', false);
    fact('CSSImportRule', 'supportsText', [IMPORT], 'supportsText', false);
    accessor('CSSImportRule', 'styleSheet', function () {
        const node = nodeIs(this, IMPORT);
        const state = node[SHEET];
        // Only an import that is a rule of a sheet, with conditions that
        // hold, loads one: the nth such import of its sheet.
        if (state === null || state === undefined || !N.get(node[PAYLOAD], 'supported')) return null;
        const all = rulesOf(state);
        let nth = 0;
        for (let i = 0; i < all.length; i++) {
            if (all[i] === node) break;
            if (all[i][KIND] === IMPORT && N.get(all[i][PAYLOAD], 'supported')) nth++;
        }
        const id = N.importSheet(state.id, nth);
        return id === null ? null : sheetFor(id, this);
    });

    // ----- keyframes -----
    const K = 'CSSKeyframesRule';
    fact(K, 'name', [KEYFRAMES], 'name', true);
    accessor(K, 'cssRules', function () {
        const node = nodeIs(this, KEYFRAMES);
        if (node[LIST] === undefined) node[LIST] = ruleList(this, function () { return childrenOf(node); });
        return node[LIST];
    });
    accessor(K, 'length', function () { return nodeIs(this, KEYFRAMES)[KIDS].length; });
    function findFrame(node, select) {
        const key = N.keyText('' + select);
        if (key === null) return -1;
        const kids = childrenOf(node);
        for (let i = kids.length - 1; i >= 0; i--) if (N.get(kids[i][PAYLOAD], 'keyText') === key) return i;
        return -1;
    }
    method(K, 'appendRule', 1, function (rule) {
        const node = nodeIs(this, KEYFRAMES);
        need(1, arguments.length, "'appendRule' on 'CSSKeyframesRule'");
        const frame = N.parseKeyframe('' + rule);
        if (frame === null) return;
        const kids = childrenOf(node);
        frame[UP] = node;
        kids[kids.length] = frame;
        touch(node);
    });
    method(K, 'deleteRule', 1, function (select) {
        const node = nodeIs(this, KEYFRAMES);
        need(1, arguments.length, "'deleteRule' on 'CSSKeyframesRule'");
        const at = findFrame(node, select);
        if (at < 0) return;
        const gone = apply(splice, node[KIDS], [at, 1])[0];
        gone[UP] = null;
        touch(node);
    });
    method(K, 'findRule', 1, function (select) {
        const node = nodeIs(this, KEYFRAMES);
        need(1, arguments.length, "'findRule' on 'CSSKeyframesRule'");
        const at = findFrame(node, select);
        return at < 0 ? null : wrapRule(node[KIDS][at]);
    });
    define(protos[KEYFRAMES], iterator, { value: arrayValues, writable: true, enumerable: false, configurable: true });
    accessor('CSSKeyframeRule', 'keyText', function () { return N.get(nodeIs(this, KEYFRAME)[PAYLOAD], 'keyText'); }, function (v) {
        const node = nodeIs(this, KEYFRAME);
        if (!N.set(node[PAYLOAD], 'keyText', '' + v)) throw new DOMException("Failed to set the 'keyText' property on 'CSSKeyframeRule': The key '" + v + "' is invalid and cannot be parsed", 'SyntaxError');
        touch(node);
    });
    styleMember('CSSKeyframeRule', [KEYFRAME], true);

    // ----- StyleSheet and CSSStyleSheet -----
    const S = 'StyleSheet', C = 'CSSStyleSheet';
    accessor(S, 'type', function () { stateOf(this); return 'text/css'; });
    accessor(S, 'href', function () { return info(stateOf(this))[1]; });
    accessor(S, 'ownerNode', function () { return info(stateOf(this))[0]; });
    accessor(S, 'parentStyleSheet', function () { const parent = info(stateOf(this))[5]; return parent === null ? null : sheetFor(parent); });
    accessor(S, 'title', function () { return info(stateOf(this))[2]; });
    accessor(S, 'media', function () {
        const state = stateOf(this);
        if (state.media === null) state.media = mediaList(function () { return info(state)[3]; }, function (text) { N.setMedia(state.id, text); });
        return state.media;
    }, function (v) { rGet(this, 'media').mediaText = v; });
    accessor(S, 'disabled', function () { return info(stateOf(this))[4]; }, function (v) { N.setDisabled(stateOf(this).id, !!v); });
    accessor(C, 'ownerRule', function () { const state = stateOf(this); return info(state)[5] === null ? null : state.ownerRule; });
    function sheetRules(sheet, what) {
        const state = stateOf(sheet);
        readable(state, what);
        if (state.list === null) state.list = ruleList(sheet, function () { return rulesOf(state); });
        return state.list;
    }
    accessor(C, 'cssRules', function () { return sheetRules(this, "read the 'cssRules' property from"); });
    accessor(C, 'rules', function () { return sheetRules(this, "read the 'rules' property from"); });
    function insertRule(sheet, rule, index) {
        const state = stateOf(sheet);
        readable(state, "execute 'insertRule' on");
        unlocked(state, "execute 'insertRule' on");
        const at = insertInto(rulesOf(state), null, state, rule, index, 'CSSStyleSheet', true, info(state)[8]);
        touchSheet(state);
        return at;
    }
    function deleteRule(sheet, index) {
        const state = stateOf(sheet);
        readable(state, "execute 'deleteRule' on");
        unlocked(state, "execute 'deleteRule' on");
        deleteFrom(rulesOf(state), index, 'CSSStyleSheet', true);
        touchSheet(state);
    }
    method(C, 'insertRule', 1, function (rule, index) {
        stateOf(this);
        need(1, arguments.length, "'insertRule' on 'CSSStyleSheet'");
        return insertRule(this, '' + rule, index === undefined ? 0 : toIndex(index));
    });
    method(C, 'deleteRule', 1, function (index) {
        stateOf(this);
        need(1, arguments.length, "'deleteRule' on 'CSSStyleSheet'");
        deleteRule(this, toIndex(index));
    });
    method(C, 'addRule', 0, function (selector, style, index) {
        const state = stateOf(this);
        const text = (selector === undefined ? 'undefined' : '' + selector) + ' { ' + (style === undefined ? 'undefined' : '' + style) + ' }';
        readable(state, "execute 'addRule' on");
        insertRule(this, text, index === undefined ? rulesOf(state).length : toIndex(index));
        return -1;
    });
    method(C, 'removeRule', 0, function (index) { stateOf(this); deleteRule(this, index === undefined ? 0 : toIndex(index)); });
    // CSSOM "synchronously replace the rules": imports are left out.
    function replaceRules(state, text) {
        const tree = N.parseSheet(text, state.id), kept = [];
        for (let i = 0; i < tree.length; i++) if (tree[i][KIND] !== IMPORT) kept[kept.length] = tree[i];
        if (state.rules !== null) for (let i = 0; i < state.rules.length; i++) { state.rules[i][UP] = null; state.rules[i][SHEET] = null; }
        // The same list object keeps standing for the sheet's rules.
        const list = state.rules === null ? [] : state.rules;
        apply(splice, list, [0, list.length]);
        for (let i = 0; i < kept.length; i++) list[i] = kept[i];
        state.rules = link(list, null, state);
        touchSheet(state);
    }
    method(C, 'replace', 1, function (text) {
        try {
            const state = stateOf(this);
            need(1, arguments.length, "'replace' on 'CSSStyleSheet'");
            text = '' + text;
            if (!info(state)[8]) throw new DOMException("Failed to execute 'replace' on 'CSSStyleSheet': Can't call replace on non-constructed CSSStyleSheets.", 'NotAllowedError');
            unlocked(state, "execute 'replace' on");
            replaceRules(state, text);
            return apply(resolved, PromiseC, [this]);
        } catch (e) {
            return apply(rejected, PromiseC, [e]);
        }
    });
    method(C, 'replaceSync', 1, function (text) {
        const state = stateOf(this);
        need(1, arguments.length, "'replaceSync' on 'CSSStyleSheet'");
        if (!info(state)[8]) throw new DOMException("Failed to execute 'replaceSync' on 'CSSStyleSheet': Can't call replaceSync on non-constructed CSSStyleSheets.", 'NotAllowedError');
        unlocked(state, "execute 'replaceSync' on");
        replaceRules(state, '' + text);
    });
    // `new CSSStyleSheet(options)`: called with the new target.
    out.construct = function (options) {
        let media = '', disabled = false, base;
        if (options !== undefined && options !== null) {
            if (typeof options !== 'object' && typeof options !== 'function') throw new TE("Failed to construct 'CSSStyleSheet': The provided value is not of type 'CSSStyleSheetInit'.");
            const b = options.baseURL, d = options.disabled, m = options.media;
            if (b !== undefined) base = '' + b;
            if (d !== undefined) disabled = !!d;
            if (m !== undefined) media = m !== null && typeof m === 'object' && apply(wmHas, medias, [m]) ? mediaText(m) : '' + m;
        }
        const id = N.construct(media, disabled, base);
        if (id === 0) throw new DOMException("Failed to construct 'CSSStyleSheet': Constructing a CSSStyleSheet with a baseURL that is not a valid URL is not allowed.", 'NotAllowedError');
        const sheet = sheetFor(id);
        // A subclass's instance has its prototype.
        const proto = this === null || this === undefined ? undefined : this.prototype;
        if (proto !== null && typeof proto === 'object' && proto !== sheetProto) Object.setPrototypeOf(sheet, proto);
        return sheet;
    };

    // ----- the document and the elements -----
    let sheetList = null;
    accessor('Document', 'styleSheets', function () {
        if (this !== document) throw illegal();
        if (sheetList === null) sheetList = indexed(sheetListProto, function () { return N.list().length; }, function (i) { return sheetFor(N.list()[i]); });
        return sheetList;
    });
    // `adoptedStyleSheets`: an observable array of constructed sheets.
    const adopted = [];
    function adoptable(v) {
        const state = v !== null && typeof v === 'object' ? apply(wmGet, states, [v]) : undefined;
        if (state === undefined) throw new TE("Failed to set the 'adoptedStyleSheets' property on 'Document': Failed to convert value to 'CSSStyleSheet'.");
        if (!info(state)[8]) throw new DOMException("Failed to set the 'adoptedStyleSheets' property on 'Document': Can't adopt non-constructed stylesheets.", 'NotAllowedError');
        return state;
    }
    function adoptNow() {
        const ids = [];
        for (let i = 0; i < adopted.length; i++) if (i in adopted) ids[ids.length] = apply(wmGet, states, [adopted[i]]).id;
        N.adopt(ids);
    }
    const adoptedProxy = new P(adopted, {
        __proto__: null,
        defineProperty: function (t, k, d) {
            if (isIndex(k) >= 0) {
                if (!('value' in d)) return false;
                adoptable(d.value);
                if (!define(t, k, { value: d.value, writable: true, enumerable: true, configurable: true })) return false;
                adoptNow();
                return true;
            }
            const done = define(t, k, d);
            if (done && k === 'length') adoptNow();
            return done;
        },
        deleteProperty: function (t, k) {
            const done = rDelete(t, k);
            if (done && isIndex(k) >= 0) adoptNow();
            return done;
        }
    });
    accessor('Document', 'adoptedStyleSheets', function () {
        if (this !== document) throw illegal();
        return adoptedProxy;
    }, function (v) {
        if (this !== document) throw illegal();
        if (v === null || (typeof v !== 'object' && typeof v !== 'function') || v[iterator] === undefined) throw new TE("Failed to set the 'adoptedStyleSheets' property on 'Document': The provided value cannot be converted to a sequence.");
        const given = arrayFrom(v);
        for (let i = 0; i < given.length; i++) adoptable(given[i]);
        apply(splice, adopted, [0, adopted.length]);
        for (let i = 0; i < given.length; i++) adopted[i] = given[i];
        adoptNow();
    });
    function elementSheet(element) { const id = N.sheetOf(element); return id === null ? null : sheetFor(id); }
    const localNameOf = describe(Element.prototype, 'localName').get, namespaceOf = describe(Element.prototype, 'namespaceURI').get;
    function el(o, name) {
        let found = null;
        try { if (apply(namespaceOf, o, []) === 'http://www.w3.org/1999/xhtml') found = apply(localNameOf, o, []); } catch (e) { found = null; }
        if (found !== name) throw illegal();
        return o;
    }
    accessor('HTMLLinkElement', 'sheet', function () { return elementSheet(el(this, 'link')); });
    accessor('HTMLStyleElement', 'sheet', function () { return elementSheet(el(this, 'style')); });
    accessor('HTMLStyleElement', 'disabled', function () {
        const id = N.sheetOf(el(this, 'style'));
        return id === null ? false : !!N.slot(id)[4];
    }, function (v) {
        const id = N.sheetOf(el(this, 'style'));
        if (id !== null) N.setDisabled(id, !!v);
    });
    return out;
})"#;

/// Register the interfaces; after every element interface exists.
pub(crate) fn register(context: &mut Context) -> JsResult<()> {
    for &(name, parent) in INTERFACES {
        let parent = if parent.is_empty() { None } else { crate::members::interface_pair(parent, context)? };
        if name == "CSSStyleSheet" {
            crate::window::interface_with(name, parent, NativeFunction::from_fn_ptr(sheet_constructor), context)?;
        } else {
            crate::window::interface(name, parent, context)?;
        }
    }
    // `CSSRule`'s constants, on the interface object and its prototype.
    if let Some((proto, constructor)) = crate::members::interface_pair("CSSRule", context)? {
        for &(name, value) in RULE_TYPES {
            for object in [&proto, &constructor] {
                object.define_property_or_throw(
                    JsString::from(name),
                    PropertyDescriptor::builder().value(value).writable(false).enumerable(true).configurable(false),
                    context,
                )?;
            }
        }
    }
    type Native = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;
    let natives: &[(&str, Native)] = &[
        ("sheetOf", sheet_of),
        ("list", list),
        ("slot", slot),
        ("setDisabled", set_disabled),
        ("setMedia", set_media),
        ("rules", rules),
        ("commit", commit),
        ("construct", construct),
        ("adopt", adopt),
        ("parseSheet", parse_sheet),
        ("parseRule", parse_rule_node),
        ("parseKeyframe", parse_keyframe_node),
        ("keyText", key_text),
        ("mediaOne", media_one),
        ("importSheet", import_sheet),
        ("get", field_get),
        ("set", field_set),
        ("text", rule_text),
        ("style", rule_style),
    ];
    let table = JsObject::with_null_proto();
    for &(name, function) in natives {
        let function = FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(function)).build();
        table.set(JsString::from(name), function, false, context)?;
    }
    let global = context.global_object();
    let mut given: Vec<JsValue> = vec![table.into()];
    for name in ["document", "DOMException", "Promise"] {
        given.push(global.get(JsString::from(name), context)?);
    }
    let factory = context.eval(Source::from_bytes(SCRIPTED.as_bytes()))?;
    let Some(entries) = factory.as_object().map(|f| f.call(&JsValue::undefined(), &given, context)).transpose()?.and_then(|v| v.as_object()) else {
        return Ok(());
    };
    dom(context)?.borrow_mut().css.construct = entries.get(js_string!("construct"), context)?.as_object();
    crate::members::install(&entries, context)
}
