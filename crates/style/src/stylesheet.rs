//! Stylesheet and declaration-block parsing over cssparser's rule framework.

use cssparser::{
    AtRuleParser, CowRcStr, DeclarationParser, ParseError, Parser, ParserInput, ParserState,
    QualifiedRuleParser, RuleBodyItemParser, RuleBodyParser, StyleSheetParser, match_ignore_ascii_case,
};

use std::sync::Arc;

use crate::custom::contains_var;
use crate::media::MediaQueryList;
use crate::properties::{CustomValue, Declaration, DeclaredValue, longhands_of, parse_property};
use crate::selector_impl::{Selectors, parse_selectors};

/// Where a stylesheet comes from; decides cascade order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Origin {
    UserAgent,
    Author,
}

#[derive(Debug, Clone)]
pub struct StyleRule {
    pub selectors: Selectors,
    pub declarations: Vec<Declaration>,
}

/// `@supports`: its condition as written, whether it holds, its rules
/// (applied when it holds).
#[derive(Debug, Clone)]
pub struct SupportsRule {
    pub condition: Arc<str>,
    pub holds: bool,
    pub rules: Vec<Rule>,
}

/// `@layer`: a block (`rules`, with one name or none) or a statement
/// (names only). The rules apply in source order; layer order is not
/// part of the cascade here.
#[derive(Debug, Clone)]
pub struct LayerRule {
    pub names: Vec<Arc<str>>,
    pub rules: Option<Vec<Rule>>,
}

/// `@import`.
#[derive(Debug, Clone)]
pub struct ImportRule {
    /// The target as written, and resolved against the sheet's URL.
    pub href: Arc<str>,
    pub url: Arc<str>,
    pub media: MediaQueryList,
    /// `layer` (the empty name) or `layer(name)`.
    pub layer: Option<Arc<str>>,
    /// The inside of `supports()`, and whether it holds (an import whose
    /// condition does not hold is not fetched).
    pub supports: Option<Arc<str>>,
    pub supported: bool,
}

/// One keyframe: its offsets in percent, its declarations.
#[derive(Debug, Clone)]
pub struct Keyframe {
    pub offsets: Vec<f32>,
    pub declarations: Vec<Declaration>,
}

/// `@keyframes`. Kept for the CSSOM; nothing animates from it here.
#[derive(Debug, Clone)]
pub struct KeyframesRule {
    pub name: Arc<str>,
    pub frames: Vec<Keyframe>,
}

/// What an at-rule kept for the CSSOM alone holds after its prelude.
#[derive(Debug, Clone)]
pub enum AtBody {
    /// `@namespace …;`
    Statement,
    /// `@container`, `@scope`, `@starting-style`.
    Rules(Vec<Rule>),
    /// Descriptors as written (`@property`, `@counter-style`,
    /// `@font-palette-values`, `@position-try`, `@view-transition`, an
    /// `@font-face` with no family or source).
    Descriptors(Vec<(Arc<str>, Arc<str>)>),
    /// `@page`'s declarations.
    Declarations(Vec<Declaration>),
}

/// An at-rule the cascade does not read: its name in lower case, its
/// prelude in its normal form, its body.
#[derive(Debug, Clone)]
pub struct AtRule {
    pub name: Arc<str>,
    pub prelude: Arc<str>,
    pub body: AtBody,
}

#[derive(Debug, Clone)]
pub enum Rule {
    Style(StyleRule),
    /// The query is boxed, like the other large and rarely read parts
    /// below: the cascade walks lists of rules, and a rule is as small
    /// as it was when these were not kept.
    Media(Box<MediaQueryList>, Vec<Rule>),
    /// `@font-face` ("Working sites first" line 6).
    FontFace(Arc<crate::fontface::FontFaceRule>),
    Supports(SupportsRule),
    Layer(LayerRule),
    Import(Box<ImportRule>),
    Keyframes(KeyframesRule),
    Keyframe(Keyframe),
    At(Box<AtRule>),
}

impl Rule {
    /// The rules the cascade reads inside this one: a `@media`'s (the
    /// caller evaluates its query), a holding `@supports`'s, a `@layer`
    /// block's.
    pub fn applied_children(&self) -> Option<&[Rule]> {
        match self {
            Rule::Media(_, rules) => Some(rules),
            Rule::Supports(s) if s.holds => Some(&s.rules),
            Rule::Layer(LayerRule { rules: Some(rules), .. }) => Some(rules),
            _ => None,
        }
    }

    /// The child rules of a grouping rule, whether applied or not.
    pub fn children(&self) -> Option<&Vec<Rule>> {
        match self {
            Rule::Media(_, rules) => Some(rules),
            Rule::Supports(s) => Some(&s.rules),
            Rule::Layer(l) => l.rules.as_ref(),
            Rule::At(a) => match &a.body {
                AtBody::Rules(rules) => Some(rules),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn children_mut(&mut self) -> Option<&mut Vec<Rule>> {
        match self {
            Rule::Media(_, rules) => Some(rules),
            Rule::Supports(s) => Some(&mut s.rules),
            Rule::Layer(l) => l.rules.as_mut(),
            Rule::At(a) => match &mut a.body {
                AtBody::Rules(rules) => Some(rules),
                _ => None,
            },
            _ => None,
        }
    }

    /// CSSOM "serialize a CSS rule", with the serializations of a
    /// grouping rule's children given (`children` is not read for other
    /// rules).
    pub fn text_with(&self, children: &[String]) -> String {
        use crate::tokens::{identifier, string};
        let block = |head: String| {
            let mut out = head;
            out.push_str(" {\n");
            for c in children {
                out.push_str("  ");
                out.push_str(c);
                out.push('\n');
            }
            out.push('}');
            out
        };
        let declarations = |head: String, body: String| {
            if body.is_empty() { format!("{head} {{ }}") } else { format!("{head} {{ {body} }}") }
        };
        let descriptors = |list: &[(Arc<str>, Arc<str>)]| {
            list.iter().map(|(n, v)| format!("{n}: {v};")).collect::<Vec<_>>().join(" ")
        };
        match self {
            Rule::Style(s) => declarations(selector_text(&s.selectors), crate::serialize::serialize_block(&s.declarations)),
            Rule::Media(q, _) => {
                let text = q.text();
                block(if text.is_empty() { "@media".to_owned() } else { format!("@media {text}") })
            }
            Rule::Supports(s) => block(format!("@supports {}", s.condition)),
            Rule::Layer(l) => match &l.rules {
                Some(_) if l.names.is_empty() => block("@layer".to_owned()),
                Some(_) => block(format!("@layer {}", l.names[0])),
                None => format!("@layer {};", l.names.join(", ")),
            },
            Rule::Import(i) => {
                let mut out = format!("@import url({})", string(&i.href));
                match i.layer.as_deref() {
                    Some("") => out.push_str(" layer"),
                    Some(name) => {
                        out.push_str(" layer(");
                        out.push_str(name);
                        out.push(')');
                    }
                    None => {}
                }
                if let Some(s) = &i.supports {
                    out.push_str(" supports(");
                    out.push_str(s);
                    out.push(')');
                }
                let media = i.media.text();
                if !media.is_empty() {
                    out.push(' ');
                    out.push_str(&media);
                }
                out.push(';');
                out
            }
            Rule::FontFace(f) => declarations("@font-face".to_owned(), descriptors(&f.descriptors)),
            Rule::Keyframes(k) => {
                // A name that is a keyword cannot be written as an
                // identifier.
                let reserved = ["none", "initial", "inherit", "unset", "revert", "revert-layer", "default"]
                    .iter()
                    .any(|r| k.name.eq_ignore_ascii_case(r));
                let name = if reserved { string(&k.name) } else { identifier(&k.name) };
                block(format!("@keyframes {name}"))
            }
            Rule::Keyframe(k) => declarations(keyframe_text(&k.offsets), crate::serialize::serialize_block(&k.declarations)),
            Rule::At(a) => {
                let head = if a.prelude.is_empty() { format!("@{}", a.name) } else { format!("@{} {}", a.name, a.prelude) };
                match &a.body {
                    AtBody::Statement => format!("{head};"),
                    AtBody::Rules(_) => block(head),
                    AtBody::Descriptors(list) => declarations(head, descriptors(list)),
                    AtBody::Declarations(d) => declarations(head, crate::serialize::serialize_block(d)),
                }
            }
        }
    }

    /// CSSOM "serialize a CSS rule".
    pub fn css_text(&self) -> String {
        let children: Vec<String> = match self {
            Rule::Keyframes(k) => k.frames.iter().map(|f| Rule::Keyframe(f.clone()).css_text()).collect(),
            _ => self.children().map(|c| c.iter().map(Rule::css_text).collect()).unwrap_or_default(),
        };
        self.text_with(&children)
    }
}

/// A selector list as the CSSOM serializes it (`selectorText`).
pub fn selector_text(selectors: &Selectors) -> String {
    use cssparser::ToCss;
    selectors.to_css_string()
}

/// A keyframe's selector (`keyText`): its offsets as percentages.
pub fn keyframe_text(offsets: &[f32]) -> String {
    offsets.iter().map(|o| format!("{}%", crate::values::css_number(*o))).collect::<Vec<_>>().join(", ")
}

/// A keyframe selector (`from`, `to`, percentages from 0% to 100%, comma
/// separated) as offsets in percent; none when `text` is not one.
pub fn parse_keyframe_selector(text: &str) -> Option<Vec<f32>> {
    let mut input = ParserInput::new(text);
    let mut parser = Parser::new(&mut input);
    parser.parse_entirely(keyframe_offsets).ok()
}

fn keyframe_offsets<'i>(input: &mut Parser<'i, '_>) -> Result<Vec<f32>, ParseError<'i, ()>> {
    input.parse_comma_separated(|i| {
        let location = i.current_source_location();
        match i.next()?.clone() {
            cssparser::Token::Ident(name) if name.eq_ignore_ascii_case("from") => Ok(0.0),
            cssparser::Token::Ident(name) if name.eq_ignore_ascii_case("to") => Ok(100.0),
            cssparser::Token::Percentage { unit_value, .. } if (0.0..=1.0).contains(&unit_value) => Ok(unit_value * 100.0),
            t => Err(location.new_unexpected_token_error(t)),
        }
    })
}

/// One keyframe rule (`50% { opacity: 0 }`), as `CSSKeyframesRule`'s
/// `appendRule` takes it; none when `css` is not one.
pub fn parse_keyframe_rule(css: &str) -> Option<Keyframe> {
    let mut input = ParserInput::new(css);
    let mut parser = Parser::new(&mut input);
    let (mut frames, failed) = parse_keyframes(&mut parser);
    if frames.len() == 1 && !failed { frames.pop() } else { None }
}

/// The keyframes of an `@keyframes` block (what is not a keyframe in it
/// is left out), and whether anything was left out.
fn parse_keyframes(input: &mut Parser<'_, '_>) -> (Vec<Keyframe>, bool) {
    let mut list = KeyframeList;
    let mut out = Vec::new();
    let mut failed = false;
    for item in RuleBodyParser::new(input, &mut list) {
        match item {
            Ok(frame) => out.push(frame),
            Err(_) => failed = true,
        }
    }
    (out, failed)
}

struct KeyframeList;

impl<'i> QualifiedRuleParser<'i> for KeyframeList {
    type Prelude = Vec<f32>;
    type QualifiedRule = Keyframe;
    type Error = ();

    fn parse_prelude<'t>(&mut self, input: &mut Parser<'i, 't>) -> Result<Vec<f32>, ParseError<'i, ()>> {
        keyframe_offsets(input)
    }

    fn parse_block<'t>(&mut self, offsets: Vec<f32>, _start: &ParserState, input: &mut Parser<'i, 't>) -> Result<Keyframe, ParseError<'i, ()>> {
        // `!important` is not valid in a keyframe: such a declaration is
        // ignored (CSS Animations 1 §3).
        let mut declarations = parse_declarations(input);
        declarations.retain(|d| !d.important);
        Ok(Keyframe { offsets, declarations })
    }
}

impl<'i> AtRuleParser<'i> for KeyframeList {
    type Prelude = ();
    type AtRule = Keyframe;
    type Error = ();
}

impl<'i> DeclarationParser<'i> for KeyframeList {
    type Declaration = Keyframe;
    type Error = ();
}

impl<'i> RuleBodyItemParser<'i, Keyframe, ()> for KeyframeList {
    fn parse_declarations(&self) -> bool {
        false
    }
    fn parse_qualified(&self) -> bool {
        true
    }
}

/// Descriptors kept as written: the name in lower case (a custom name as
/// it is), the value in its normal form; each name once, the last one
/// declared at the end.
struct RawDescriptors(Vec<(Arc<str>, Arc<str>)>);

impl<'i> DeclarationParser<'i> for RawDescriptors {
    type Declaration = ();
    type Error = ();

    fn parse_value<'t>(&mut self, name: CowRcStr<'i>, input: &mut Parser<'i, 't>, _start: &ParserState) -> Result<(), ParseError<'i, ()>> {
        let start = input.position();
        while input.next().is_ok() {}
        let value = crate::tokens::normalize(input.slice_from(start).trim(), crate::tokens::Form::Value);
        if value.is_empty() {
            return Err(input.new_custom_error(()));
        }
        let name: Arc<str> = if name.starts_with("--") { Arc::from(&*name) } else { Arc::from(name.to_ascii_lowercase()) };
        self.0.retain(|(n, _)| *n != name);
        self.0.push((name, Arc::from(value)));
        Ok(())
    }
}

impl<'i> AtRuleParser<'i> for RawDescriptors {
    type Prelude = ();
    type AtRule = ();
    type Error = ();
}

impl<'i> QualifiedRuleParser<'i> for RawDescriptors {
    type Prelude = ();
    type QualifiedRule = ();
    type Error = ();
}

impl<'i> RuleBodyItemParser<'i, (), ()> for RawDescriptors {
    fn parse_declarations(&self) -> bool {
        true
    }
    fn parse_qualified(&self) -> bool {
        false
    }
}

/// Whether the at-rule `at` (its name in lower case) takes the descriptor
/// `name` (in lower case): `@property` (CSS Properties and Values 1 §2),
/// `@counter-style` (CSS Counter Styles 3 §3), `@font-palette-values` (CSS
/// Fonts 4 §9.2), `@position-try` (CSS Anchor Positioning 1 §5.3),
/// `@view-transition` (CSS View Transitions 2 §3.1), `@font-face`.
pub fn at_descriptor(at: &str, name: &str) -> bool {
    match at {
        "property" => matches!(name, "syntax" | "inherits" | "initial-value"),
        "counter-style" => matches!(
            name,
            "system" | "symbols" | "additive-symbols" | "negative" | "prefix" | "suffix" | "range" | "pad" | "speak-as" | "fallback"
        ),
        "font-palette-values" => matches!(name, "font-family" | "base-palette" | "override-colors"),
        "view-transition" => matches!(name, "navigation" | "types"),
        "position-try" => {
            matches!(
                name,
                "top" | "right" | "bottom" | "left" | "inset" | "inset-block" | "inset-inline" | "inset-block-start" | "inset-block-end"
                    | "inset-inline-start" | "inset-inline-end" | "margin" | "margin-top" | "margin-right" | "margin-bottom" | "margin-left"
                    | "margin-block" | "margin-inline" | "margin-block-start" | "margin-block-end" | "margin-inline-start" | "margin-inline-end"
                    | "width" | "height" | "min-width" | "min-height" | "max-width" | "max-height" | "block-size" | "inline-size"
                    | "min-block-size" | "min-inline-size" | "max-block-size" | "max-inline-size" | "align-self" | "justify-self"
                    | "place-self" | "position-anchor" | "position-area"
            )
        }
        "font-face" => crate::fontface::is_font_face_descriptor(name),
        _ => false,
    }
}

/// A descriptor list as written (`a: b; c: d`), as an at-rule's block
/// holds it.
pub fn parse_descriptors(css: &str) -> Vec<(Arc<str>, Arc<str>)> {
    let mut input = ParserInput::new(css);
    let mut parser = Parser::new(&mut input);
    raw_descriptors(&mut parser)
}

fn raw_descriptors(input: &mut Parser<'_, '_>) -> Vec<(Arc<str>, Arc<str>)> {
    let mut raw = RawDescriptors(Vec::new());
    for item in RuleBodyParser::new(input, &mut raw) {
        let _ = item;
    }
    raw.0
}

/// One rule from `css`, as `insertRule` takes it (CSSOM "parse a CSS
/// rule"): none when `css` is not exactly one valid rule. Its URLs
/// resolve against `base` and carry `referrer`.
pub fn parse_rule(css: &str, base: Option<&url::Url>, referrer: Option<&Arc<browser_ipc_types::RequestReferrer>>) -> Option<Rule> {
    let mut input = ParserInput::new(css);
    let mut parser = Parser::new(&mut input);
    let mut top = TopLevel { imports: Vec::new(), stage: 0 };
    let mut found: Option<Rule> = None;
    for item in StyleSheetParser::new(&mut parser, &mut top) {
        match item {
            Ok(Some(rule)) if found.is_none() => found = Some(rule),
            // `@charset` is not a rule; anything else is one too many or
            // not valid.
            _ => return None,
        }
    }
    let mut rule = found?;
    resolve_rule_urls(std::slice::from_mut(&mut rule), base, referrer);
    Some(rule)
}

/// Make the URLs in `rules` absolute against `base` (when there is one)
/// and give what they fetch `referrer`.
fn resolve_rule_urls(rules: &mut [Rule], base: Option<&url::Url>, referrer: Option<&Arc<browser_ipc_types::RequestReferrer>>) {
    let declarations = |decls: &mut [Declaration]| {
        if let Some(base) = base {
            resolve_declaration_urls_from(decls, base, referrer);
        }
    };
    for r in rules {
        match r {
            Rule::Style(s) => declarations(&mut s.declarations),
            Rule::Media(_, inner) => resolve_rule_urls(inner, base, referrer),
            Rule::Supports(s) => resolve_rule_urls(&mut s.rules, base, referrer),
            Rule::Layer(l) => {
                if let Some(inner) = &mut l.rules {
                    resolve_rule_urls(inner, base, referrer);
                }
            }
            Rule::FontFace(face) => {
                let face = Arc::make_mut(face);
                face.referrer = referrer.cloned();
                if let Some(base) = base {
                    for s in &mut face.sources {
                        if let crate::fontface::FontSource::Url { url, .. } = s
                            && let Ok(abs) = base.join(url)
                        {
                            *url = Arc::from(abs.as_str());
                        }
                    }
                }
            }
            Rule::Import(i) => {
                if let Some(base) = base
                    && let Ok(abs) = base.join(&i.href)
                {
                    i.url = Arc::from(abs.as_str());
                }
            }
            Rule::Keyframes(k) => {
                for f in &mut k.frames {
                    declarations(&mut f.declarations);
                }
            }
            Rule::Keyframe(k) => declarations(&mut k.declarations),
            Rule::At(a) => match &mut a.body {
                AtBody::Rules(inner) => resolve_rule_urls(inner, base, referrer),
                AtBody::Declarations(d) => declarations(d),
                AtBody::Statement | AtBody::Descriptors(_) => {}
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct Stylesheet {
    pub origin: Origin,
    pub rules: Vec<Rule>,
    /// `@import` URLs found at the top of the sheet, in order. The loader
    /// fetches them and inserts the resulting sheets before this one.
    pub imports: Vec<(String, MediaQueryList)>,
    /// An external sheet's URL and its response's referrer policy: the
    /// `Referer` of what it fetches (its `url()`s, `@font-face` sources
    /// and `@import`s); none for an inline sheet, whose fetches are the
    /// document's.
    pub referrer: Option<Arc<browser_ipc_types::RequestReferrer>>,
}

impl Stylesheet {
    pub fn parse(css: &str, origin: Origin) -> Self {
        Self::parse_with_base(css, origin, None)
    }

    /// Parse an external sheet fetched from `url`: URLs resolve against
    /// `url`, and its fetches carry `referrer` (the sheet's response URL
    /// and the policy its response gave, `Empty` without one).
    pub fn parse_external(css: &str, origin: Origin, url: &url::Url, referrer: browser_ipc_types::RequestReferrer) -> Self {
        let mut sheet = Self::parse_unresolved(css, origin);
        sheet.referrer = Some(Arc::new(referrer));
        sheet.resolve_urls(url);
        sheet
    }

    /// Parse, resolving `url()` values and `@import` targets against the
    /// sheet's own URL so they are absolute from here on.
    pub fn parse_with_base(css: &str, origin: Origin, base: Option<&url::Url>) -> Self {
        let mut sheet = Self::parse_unresolved(css, origin);
        if let Some(base) = base {
            sheet.resolve_urls(base);
        }
        sheet
    }

    fn parse_unresolved(css: &str, origin: Origin) -> Self {
        let mut input = ParserInput::new(css);
        let mut parser = Parser::new(&mut input);
        let mut rule_parser = TopLevel {
            imports: Vec::new(),
            stage: 0,
        };
        let mut rules = Vec::new();
        for r in StyleSheetParser::new(&mut parser, &mut rule_parser) {
            match r {
                Ok(Some(rule)) => rules.push(rule),
                Ok(None) => {}
                Err(_) => {} // invalid rule: skipped, as the spec requires
            }
        }
        Self {
            origin,
            rules,
            imports: rule_parser.imports,
            referrer: None,
        }
    }

    fn resolve_urls(&mut self, base: &url::Url) {
        let referrer = self.referrer.clone();
        resolve_rule_urls(&mut self.rules, Some(base), referrer.as_ref());
        for (u, _) in &mut self.imports {
            if let Ok(abs) = base.join(u) {
                *u = abs.to_string();
            }
        }
    }

    /// A sheet of `rules` as a script left them (the CSSOM): its imports
    /// are the `@import` rules among them whose conditions hold.
    pub fn from_rules(rules: Vec<Rule>, referrer: Option<Arc<browser_ipc_types::RequestReferrer>>) -> Self {
        let imports = rules
            .iter()
            .filter_map(|r| match r {
                Rule::Import(i) if i.supported => Some((i.url.to_string(), i.media.clone())),
                _ => None,
            })
            .collect();
        Self {
            origin: Origin::Author,
            rules,
            imports,
            referrer,
        }
    }

    /// The style and `@font-face` rules the cascade reads, whatever the
    /// viewport.
    pub fn rule_count(&self) -> usize {
        fn count(rules: &[Rule]) -> usize {
            rules
                .iter()
                .map(|r| match r {
                    Rule::Style(_) | Rule::FontFace(_) => 1,
                    other => other.applied_children().map_or(0, count),
                })
                .sum()
        }
        count(&self.rules)
    }
}

/// Make every `url()` in `decls` absolute against `base` (a stylesheet's
/// URL, or the document's for a `style` attribute): background and mask
/// images (`image-set()` candidates too, and the URLs inside image
/// functions kept as written), `list-style-image`, `content` images,
/// `cursor` images, and
/// the text of custom properties and `var()` values, which is parsed
/// later per element.
pub fn resolve_declaration_urls(decls: &mut [Declaration], base: &url::Url) {
    resolve_declaration_urls_from(decls, base, None);
}

/// `resolve_declaration_urls` for an external sheet's declarations: each
/// `url()` also takes the sheet's `referrer`, and so does a `var()`
/// value, for the URLs its substitution parses later.
pub fn resolve_declaration_urls_from(
    decls: &mut [Declaration],
    base: &url::Url,
    referrer: Option<&Arc<browser_ipc_types::RequestReferrer>>,
) {
    let mut values: Vec<&mut DeclaredValue> = decls.iter_mut().map(|d| &mut d.value).collect();
    visit_values(&mut values, &mut |u| {
        if let Ok(abs) = base.join(u) {
            u.url = Arc::from(abs.as_str());
        }
        u.referrer = referrer.cloned();
    }, &mut |text| {
        if let Some(resolved) = crate::custom::resolve_urls(text, base) {
            *text = Arc::from(resolved);
        }
    });
    for v in values {
        if let DeclaredValue::Pending { referrer: r, .. } = v {
            *r = referrer.cloned();
        }
    }
}

/// Give the `url()`s a `var()` substitution parsed (`values`) the
/// referrer of the declaration that held the `var()`; none leaves them
/// to the document's.
pub fn stamp_referrer(values: &mut [DeclaredValue], referrer: Option<&Arc<browser_ipc_types::RequestReferrer>>) {
    let Some(referrer) = referrer else { return };
    let mut refs: Vec<&mut DeclaredValue> = values.iter_mut().collect();
    visit_values(&mut refs, &mut |u| u.referrer = Some(referrer.clone()), &mut |_| {});
}

/// Every `url()` of the values (background and mask images,
/// `image-set()` candidates, `list-style-image`, `content` images,
/// `cursor` images) to `url`, and every text that may hold URLs (image
/// functions kept as written, custom properties, `var()` values) to
/// `text`.
fn visit_values(
    values: &mut [&mut DeclaredValue],
    url: &mut dyn FnMut(&mut crate::properties::CssUrl),
    text: &mut dyn FnMut(&mut Arc<str>),
) {
    use crate::properties::{ImageValue, PropertyDeclaration as P};
    fn image(img: &mut ImageValue, url: &mut dyn FnMut(&mut crate::properties::CssUrl), text: &mut dyn FnMut(&mut Arc<str>)) {
        match img {
            ImageValue::Url(u) => url(u),
            ImageValue::ImageSet(set) => {
                for c in Arc::make_mut(set) {
                    image(&mut c.image, url, text);
                }
            }
            ImageValue::Function(t) => text(t),
            ImageValue::None | ImageValue::Gradient(_) => {}
        }
    }
    for v in values.iter_mut() {
        match &mut **v {
            DeclaredValue::Value(P::BackgroundImage(images) | P::MaskImage(images)) => {
                for img in images {
                    image(img, url, text);
                }
            }
            DeclaredValue::Value(P::ListStyleImage(img)) => image(img, url, text),
            DeclaredValue::Value(P::Content(crate::content::ContentValue::List(items, _))) => {
                if items.iter().any(|i| matches!(i, crate::content::ContentItem::Image(_))) {
                    for item in Arc::make_mut(items) {
                        if let crate::content::ContentItem::Image(img) = item {
                            image(img, url, text);
                        }
                    }
                }
            }
            DeclaredValue::Value(P::Cursor(c)) => {
                for i in &mut c.images {
                    url(&mut i.url);
                }
            }
            DeclaredValue::Custom {
                value: CustomValue::Raw(raw),
                ..
            }
            | DeclaredValue::Pending { raw, .. } => text(raw),
            _ => {}
        }
    }
}

/// Parse a `style=""` attribute or any bare declaration list.
pub fn parse_declaration_block(css: &str) -> Vec<Declaration> {
    let mut input = ParserInput::new(css);
    let mut parser = Parser::new(&mut input);
    parse_declarations(&mut parser)
}

/// Parse one declaration's value for `name`, as a declaration block would
/// (custom properties and `var()` values kept as text, shorthands
/// expanded, CSS-wide keywords applied). `None` when the property is not
/// supported or the value is invalid for it; the `!important` flag is not
/// part of `value` here.
pub fn parse_declaration_value(name: &str, value: &str) -> Option<Vec<DeclaredValue>> {
    let raw = value.trim();
    if name.starts_with("--") {
        let value = match_ignore_ascii_case! { raw,
            "initial" => CustomValue::Initial,
            "inherit" | "unset" | "revert" | "revert-layer" => CustomValue::Inherit,
            _ => CustomValue::Raw(Arc::from(raw)),
        };
        return Some(vec![DeclaredValue::Custom {
            name: Arc::from(name),
            value,
        }]);
    }
    if contains_var(raw) {
        longhands_of(name)?;
        return Some(vec![DeclaredValue::Pending {
            name: Arc::from(name),
            raw: Arc::from(raw),
            referrer: None,
        }]);
    }
    let mut input = ParserInput::new(raw);
    let mut parser = Parser::new(&mut input);
    let values = parse_property(name, &mut parser).ok()?;
    (!values.is_empty()).then_some(values)
}

/// Parse a declaration block as the CSSOM holds it: each longhand, custom
/// property or `var()` declaration name at most once. A later declaration
/// of the same property replaces an earlier one and takes its place at
/// the end, unless the earlier is `!important` and the later is not, in
/// which case the later is dropped (what the cascade would do with them).
pub fn parse_cssom_block(css: &str) -> Vec<Declaration> {
    let mut out: Vec<Declaration> = Vec::new();
    for d in parse_declaration_block(css) {
        let same = |x: &Declaration| match (x.value.id(), d.value.id()) {
            (Some(a), Some(b)) => a == b,
            (None, None) => x.value.property_name() == d.value.property_name(),
            _ => false,
        };
        if let Some(pos) = out.iter().position(same) {
            if out[pos].important && !d.important {
                continue;
            }
            out.remove(pos);
        }
        out.push(d);
    }
    out
}

fn parse_declarations(input: &mut Parser<'_, '_>) -> Vec<Declaration> {
    let mut body = Body;
    let mut out = Vec::new();
    for item in RuleBodyParser::new(input, &mut body) {
        if let Ok(BodyItem::Declarations(mut d)) = item {
            out.append(&mut d);
        }
    }
    out
}

// ----- top level -----

struct TopLevel {
    imports: Vec<(String, MediaQueryList)>,
    /// How far the sheet is: 0 while `@import` may still come (only
    /// `@charset`, `@layer` statements and imports so far), 1 while
    /// `@namespace` may (CSS Cascade 5 §2, CSS Namespaces 3 §2), 2 after.
    stage: u8,
}

/// What a kept at-rule's block holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BodyKind {
    Statement,
    Rules,
    Descriptors,
    Declarations,
}

enum AtPrelude {
    Media(MediaQueryList),
    Import(ImportRule),
    FontFace,
    /// The condition as written and whether it holds.
    Supports(Arc<str>, bool),
    Layer(Vec<Arc<str>>),
    Keyframes(Arc<str>),
    /// An at-rule kept for the CSSOM: name, prelude, body.
    Other(&'static str, Arc<str>, BodyKind),
    /// `@charset`: not a rule.
    Ignore,
}

/// The rest of a prelude as written, in its normal form.
fn rest_of<'i>(input: &mut Parser<'i, '_>, form: crate::tokens::Form) -> Arc<str> {
    let start = input.position();
    while input.next().is_ok() {}
    Arc::from(crate::tokens::normalize(input.slice_from(start).trim(), form))
}

/// A prelude that is one identifier (dashed when `dashed`), as written.
fn name_prelude<'i>(input: &mut Parser<'i, '_>, dashed: bool) -> Result<Arc<str>, ParseError<'i, ()>> {
    let name = input.expect_ident()?.clone();
    input.expect_exhausted()?;
    if dashed != name.starts_with("--") {
        return Err(input.new_custom_error(()));
    }
    Ok(Arc::from(crate::tokens::identifier(&name)))
}

/// `<layer-name>`: identifiers joined by dots, none of them a CSS-wide
/// keyword.
fn layer_name<'i>(input: &mut Parser<'i, '_>) -> Result<Arc<str>, ParseError<'i, ()>> {
    let mut out = String::new();
    loop {
        let part = input.expect_ident()?.clone();
        if ["initial", "inherit", "unset", "revert", "revert-layer", "default"].iter().any(|k| part.eq_ignore_ascii_case(k)) {
            return Err(input.new_custom_error(()));
        }
        out.push_str(&crate::tokens::identifier(&part));
        // A dot follows with no white space, and an identifier after it.
        let before = input.state();
        match input.next_including_whitespace() {
            Ok(cssparser::Token::Delim('.')) => out.push('.'),
            _ => {
                input.reset(&before);
                break;
            }
        }
    }
    Ok(Arc::from(out))
}

impl<'i> QualifiedRuleParser<'i> for TopLevel {
    type Prelude = Selectors;
    type QualifiedRule = Option<Rule>;
    type Error = ();

    fn parse_prelude<'t>(&mut self, input: &mut Parser<'i, 't>) -> Result<Selectors, ParseError<'i, ()>> {
        parse_selectors(input).ok_or_else(|| input.new_custom_error(()))
    }

    fn parse_block<'t>(
        &mut self,
        prelude: Selectors,
        _start: &ParserState,
        input: &mut Parser<'i, 't>,
    ) -> Result<Option<Rule>, ParseError<'i, ()>> {
        let declarations = parse_declarations(input);
        self.stage = 2;
        Ok(Some(Rule::Style(StyleRule {
            selectors: prelude,
            declarations,
        })))
    }
}

impl<'i> AtRuleParser<'i> for TopLevel {
    type Prelude = AtPrelude;
    type AtRule = Option<Rule>;
    type Error = ();

    fn parse_prelude<'t>(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
    ) -> Result<AtPrelude, ParseError<'i, ()>> {
        Ok(match_ignore_ascii_case! { &name,
            "media" => AtPrelude::Media(MediaQueryList::parse(input)),
            "import" => {
                let href = input.expect_url_or_string()?.to_string();
                // `layer` or `layer(<layer-name>)`.
                let layer: Option<Arc<str>> = input
                    .try_parse(|i| {
                        i.expect_function_matching("layer")?;
                        i.parse_nested_block(|i| {
                            let name = layer_name(i)?;
                            i.expect_exhausted()?;
                            Ok::<_, ParseError<'i, ()>>(name)
                        })
                    })
                    .ok()
                    .or_else(|| input.try_parse(|i| i.expect_ident_matching("layer")).ok().map(|()| Arc::from("")));
                // `supports(<supports-condition> | <declaration>)`: an
                // import whose condition does not hold is not fetched.
                let supports = input
                    .try_parse(|i| {
                        i.expect_function_matching("supports")?;
                        i.parse_nested_block(|i| {
                            let start = i.position();
                            let holds = i.try_parse(supports_condition).unwrap_or_else(|_| supports_declaration(i));
                            while i.next().is_ok() {}
                            Ok::<_, ParseError<'i, ()>>((Arc::<str>::from(i.slice_from(start).trim()), holds))
                        })
                    })
                    .ok();
                let media = if input.is_exhausted() { MediaQueryList::all() } else { MediaQueryList::parse(input) };
                AtPrelude::Import(ImportRule {
                    url: Arc::from(href.as_str()),
                    href: Arc::from(href),
                    media,
                    layer,
                    supported: supports.as_ref().is_none_or(|(_, holds)| *holds),
                    supports: supports.map(|(text, _)| text),
                })
            },
            // CSS Conditional 3 §2: the block applies when the condition
            // holds; a prelude that is not a condition makes no rule.
            "supports" => {
                let start = input.position();
                let holds = input.parse_entirely(supports_condition)?;
                AtPrelude::Supports(Arc::from(input.slice_from(start).trim()), holds)
            },
            "layer" => {
                let names = if input.is_exhausted() { Vec::new() } else { input.parse_comma_separated(layer_name)? };
                AtPrelude::Layer(names)
            },
            "font-face" => {
                // No prelude.
                input.expect_exhausted()?;
                AtPrelude::FontFace
            },
            "keyframes" | "-webkit-keyframes" => {
                let location = input.current_source_location();
                let name: Arc<str> = match input.next()?.clone() {
                    cssparser::Token::Ident(name)
                        if !["none", "initial", "inherit", "unset", "revert", "revert-layer", "default"]
                            .iter()
                            .any(|k| name.eq_ignore_ascii_case(k)) =>
                    {
                        Arc::from(&*name)
                    }
                    cssparser::Token::QuotedString(name) => Arc::from(&*name),
                    t => return Err(location.new_unexpected_token_error(t)),
                };
                input.expect_exhausted()?;
                AtPrelude::Keyframes(name)
            },
            "namespace" => {
                // An optional prefix, then the namespace name.
                let prefix = input.try_parse(|i| i.expect_ident().cloned()).ok();
                let url = input.expect_url_or_string()?.to_string();
                input.expect_exhausted()?;
                let target = format!("url({})", crate::tokens::string(&url));
                let prelude = match prefix {
                    Some(p) => format!("{} {target}", crate::tokens::identifier(&p)),
                    None => target,
                };
                AtPrelude::Other("namespace", Arc::from(prelude), BodyKind::Statement)
            },
            "container" => {
                // An optional name (not a keyword of the query), then the
                // query.
                let name = input
                    .try_parse(|i| {
                        let name = i.expect_ident()?.clone();
                        if ["not", "and", "or", "none"].iter().any(|k| name.eq_ignore_ascii_case(k)) {
                            return Err(i.new_custom_error::<(), ()>(()));
                        }
                        Ok(crate::tokens::identifier(&name))
                    })
                    .ok();
                let query = rest_of(input, crate::tokens::Form::Query);
                let prelude = match (name, query.is_empty()) {
                    (Some(n), false) => format!("{n} {query}"),
                    (Some(n), true) => n,
                    (None, false) => query.to_string(),
                    (None, true) => return Err(input.new_custom_error(())),
                };
                AtPrelude::Other("container", Arc::from(prelude), BodyKind::Rules)
            },
            "scope" => AtPrelude::Other("scope", rest_of(input, crate::tokens::Form::Value), BodyKind::Rules),
            "starting-style" => {
                input.expect_exhausted()?;
                AtPrelude::Other("starting-style", Arc::from(""), BodyKind::Rules)
            },
            "page" => AtPrelude::Other("page", rest_of(input, crate::tokens::Form::Value), BodyKind::Declarations),
            "property" => AtPrelude::Other("property", name_prelude(input, true)?, BodyKind::Descriptors),
            "counter-style" => {
                let name = name_prelude(input, false)?;
                // Names that cannot be defined (CSS Counter Styles 3 §3).
                if ["none", "decimal", "disc", "square", "circle", "disclosure-open", "disclosure-closed", "initial", "inherit", "unset", "revert", "revert-layer", "default"]
                    .iter()
                    .any(|k| name.eq_ignore_ascii_case(k))
                {
                    return Err(input.new_custom_error(()));
                }
                AtPrelude::Other("counter-style", name, BodyKind::Descriptors)
            },
            "font-palette-values" => AtPrelude::Other("font-palette-values", name_prelude(input, true)?, BodyKind::Descriptors),
            "position-try" => AtPrelude::Other("position-try", name_prelude(input, true)?, BodyKind::Descriptors),
            "view-transition" => {
                input.expect_exhausted()?;
                AtPrelude::Other("view-transition", Arc::from(""), BodyKind::Descriptors)
            },
            "charset" => {
                while input.next().is_ok() {}
                AtPrelude::Ignore
            },
            // An at-rule not known here makes no rule.
            _ => return Err(input.new_custom_error(())),
        })
    }

    fn rule_without_block(&mut self, prelude: AtPrelude, _start: &ParserState) -> Result<Option<Rule>, ()> {
        match prelude {
            // Only before every other rule (`@charset` and `@layer`
            // statements aside).
            AtPrelude::Import(import) if self.stage == 0 => {
                if import.supported {
                    self.imports.push((import.href.to_string(), import.media.clone()));
                }
                Ok(Some(Rule::Import(Box::new(import))))
            }
            AtPrelude::Layer(names) if !names.is_empty() => Ok(Some(Rule::Layer(LayerRule { names, rules: None }))),
            // After the imports, before everything else.
            AtPrelude::Other(name, prelude, BodyKind::Statement) if self.stage <= 1 => {
                self.stage = 1;
                Ok(Some(Rule::At(Box::new(AtRule {
                    name: Arc::from(name),
                    prelude,
                    body: AtBody::Statement,
                }))))
            }
            AtPrelude::Ignore => Ok(None),
            _ => Err(()),
        }
    }

    fn parse_block<'t>(
        &mut self,
        prelude: AtPrelude,
        _start: &ParserState,
        input: &mut Parser<'i, 't>,
    ) -> Result<Option<Rule>, ParseError<'i, ()>> {
        let rule = match prelude {
            AtPrelude::Media(media) => Rule::Media(Box::new(media), parse_nested_rules(input, self)),
            AtPrelude::Supports(condition, holds) => Rule::Supports(SupportsRule {
                condition,
                holds,
                rules: parse_nested_rules(input, self),
            }),
            AtPrelude::Layer(names) if names.len() <= 1 => Rule::Layer(LayerRule {
                names,
                rules: Some(parse_nested_rules(input, self)),
            }),
            // A rule with no family or no source is still a rule of its
            // sheet; no face comes of it.
            AtPrelude::FontFace => match crate::fontface::parse_font_face_parts(input) {
                Ok(face) => Rule::FontFace(Arc::new(face)),
                Err(descriptors) => Rule::At(Box::new(AtRule {
                    name: Arc::from("font-face"),
                    prelude: Arc::from(""),
                    body: AtBody::Descriptors(descriptors),
                })),
            },
            AtPrelude::Keyframes(name) => Rule::Keyframes(KeyframesRule {
                name,
                frames: parse_keyframes(input).0,
            }),
            AtPrelude::Other(name, prelude, kind) if kind != BodyKind::Statement => Rule::At(Box::new(AtRule {
                name: Arc::from(name),
                prelude,
                body: match kind {
                    BodyKind::Rules => AtBody::Rules(parse_nested_rules(input, self)),
                    BodyKind::Descriptors => {
                        let mut list = raw_descriptors(input);
                        list.retain(|(n, _)| at_descriptor(name, n));
                        AtBody::Descriptors(list)
                    }
                    _ => AtBody::Declarations(parse_declarations(input)),
                },
            })),
            _ => {
                while input.next().is_ok() {}
                return Err(input.new_custom_error(()));
            }
        };
        self.stage = 2;
        Ok(Some(rule))
    }
}

/// `<supports-condition>` (CSS Conditional 3 §2.1, 4 §2): `not` one
/// part, or parts joined by `and` alone or `or` alone (mixing them without
/// parentheses does not parse).
fn supports_condition<'i>(input: &mut Parser<'i, '_>) -> Result<bool, ParseError<'i, ()>> {
    if input.try_parse(|i| i.expect_ident_matching("not")).is_ok() {
        return Ok(!supports_in_parens(input)?);
    }
    let first = supports_in_parens(input)?;
    let mut result = first;
    let mut joiner: Option<bool> = None;
    loop {
        let and = if input.try_parse(|i| i.expect_ident_matching("and")).is_ok() {
            true
        } else if input.try_parse(|i| i.expect_ident_matching("or")).is_ok() {
            false
        } else {
            break;
        };
        if joiner.is_some_and(|j| j != and) {
            return Err(input.new_custom_error(()));
        }
        joiner = Some(and);
        let next = supports_in_parens(input)?;
        result = if and { result && next } else { result || next };
    }
    Ok(result)
}

/// `<supports-in-parens>`: a parenthesized condition or declaration, a
/// `selector()`, `font-format()` or `font-tech()` test, or anything else
/// in parentheses or a function (`<general-enclosed>`, false).
fn supports_in_parens<'i>(input: &mut Parser<'i, '_>) -> Result<bool, ParseError<'i, ()>> {
    let location = input.current_source_location();
    let token = input.next()?.clone();
    match token {
        cssparser::Token::ParenthesisBlock => input.parse_nested_block(|i| {
            if let Ok(b) = i.try_parse(|i| i.parse_entirely(supports_condition)) {
                return Ok(b);
            }
            Ok(supports_declaration(i))
        }),
        cssparser::Token::Function(name) => {
            let name = name.to_ascii_lowercase();
            input.parse_nested_block(|i| {
                let holds = match name.as_str() {
                    // One complex selector the engine parses, nothing in
                    // it forgiven.
                    "selector" => crate::selector_impl::supports_selector(i),
                    // One keyword (a string is not one: CSS Conditional 5
                    // §2.1) naming a format the engine decodes.
                    "font-format" => {
                        single_keyword(i).is_some_and(|k| matches!(k.as_str(), "woff2" | "woff" | "truetype" | "opentype" | "collection"))
                    }
                    // One keyword naming a technology the engine has:
                    // OpenType layout tables are shaped and variable fonts
                    // drawn.
                    "font-tech" => single_keyword(i).is_some_and(|k| matches!(k.as_str(), "features-opentype" | "variations")),
                    _ => false,
                };
                // Whatever is left belongs to the function: skipped.
                while i.next().is_ok() {}
                Ok(holds)
            })
        }
        t => Err(location.new_unexpected_token_error(t)),
    }
}

/// The lowercased identifier that is all of the input; `None` for
/// anything else (a string, a list, nothing).
fn single_keyword(input: &mut Parser<'_, '_>) -> Option<String> {
    let keyword = input.expect_ident().ok()?.to_ascii_lowercase();
    input.is_exhausted().then_some(keyword)
}

/// `<declaration>` inside parentheses: supported when the property is one
/// the engine knows (or a custom property) and the value parses for it.
fn supports_declaration(input: &mut Parser<'_, '_>) -> bool {
    let start = input.position();
    while input.next().is_ok() {}
    let text = input.slice_from(start).trim();
    let Some((name, value)) = text.split_once(':') else { return false };
    let (name, value) = (name.trim(), value.trim());
    if name.is_empty() || value.is_empty() || name.contains(char::is_whitespace) {
        return false;
    }
    if name.starts_with("--") {
        return true;
    }
    !parse_declaration_block(&format!("{name}:{value}")).is_empty()
}

/// `CSS.supports(conditionText)` (CSS Conditional 3, "The CSS namespace"):
/// the text as a `<supports-condition>`, or else as what it would be
/// inside one pair of parentheses, a bare declaration.
pub fn supports_condition_text(text: &str) -> bool {
    let mut input = ParserInput::new(text);
    let mut parser = Parser::new(&mut input);
    if parser.parse_entirely(supports_condition).unwrap_or(false) {
        return true;
    }
    let mut input = ParserInput::new(text);
    let mut parser = Parser::new(&mut input);
    supports_declaration(&mut parser)
}

/// `CSS.supports(property, value)`: the property is one the engine knows
/// (ASCII case-insensitively, nothing trimmed) and the value parses for
/// it, or the property is a custom property. `!important` is not part of
/// a value, so it fails.
pub fn supports_property_value(property: &str, value: &str) -> bool {
    let mut input = ParserInput::new(value);
    let mut parser = Parser::new(&mut input);
    if !declaration_value_tokens(&mut parser, true).unwrap_or(false) {
        return false;
    }
    if property.starts_with("--") {
        return true;
    }
    parse_declaration_value(property, value).is_some()
}

/// Whether tokens can be a `<declaration-value>` (CSS Syntax 3 §8.2): no
/// bad string or URL, no unmatched closing bracket, and at the top level
/// no semicolon and no `!`.
fn declaration_value_tokens<'i>(input: &mut Parser<'i, '_>, top: bool) -> Result<bool, ParseError<'i, ()>> {
    use cssparser::Token as T;
    loop {
        let token = match input.next() {
            Ok(t) => t.clone(),
            Err(_) => return Ok(true),
        };
        match token {
            T::BadString(_) | T::BadUrl(_) | T::CloseParenthesis | T::CloseSquareBracket | T::CloseCurlyBracket => return Ok(false),
            T::Semicolon | T::Delim('!') if top => return Ok(false),
            T::Function(_) | T::ParenthesisBlock | T::SquareBracketBlock | T::CurlyBracketBlock => {
                if !input.parse_nested_block(|i| declaration_value_tokens(i, false))? {
                    return Ok(false);
                }
            }
            _ => {}
        }
    }
}

/// Rules inside a block (`@media { ... }`).
fn parse_nested_rules(input: &mut Parser<'_, '_>, top: &mut TopLevel) -> Vec<Rule> {
    let mut nested = Nested { top };
    let mut out = Vec::new();
    for item in RuleBodyParser::new(input, &mut nested) {
        if let Ok(BodyItem::Rule(rule)) = item {
            out.push(rule);
        }
    }
    out
}

/// Items inside any `{}` block.
enum BodyItem {
    Declarations(Vec<Declaration>),
    Rule(Rule),
}

/// Body parser for style rule blocks: declarations only.
struct Body;

impl<'i> DeclarationParser<'i> for Body {
    type Declaration = BodyItem;
    type Error = ();

    fn parse_value<'t>(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
        _declaration_start: &ParserState,
    ) -> Result<BodyItem, ParseError<'i, ()>> {
        // The raw value text, up to any `!important`, for custom properties
        // and for values that reference them; both are parsed later.
        let start = input.state();
        let raw = input.parse_until_before(cssparser::Delimiter::Bang, |i| {
            let s = i.position();
            while i.next().is_ok() {}
            Ok::<_, ParseError<'i, ()>>(i.slice_from(s))
        })?;
        let raw = raw.trim();

        let values = if name.starts_with("--") {
            let value = match_ignore_ascii_case! { raw,
                "initial" => CustomValue::Initial,
                "inherit" | "unset" | "revert" | "revert-layer" => CustomValue::Inherit,
                _ => CustomValue::Raw(Arc::from(raw)),
            };
            vec![DeclaredValue::Custom {
                name: Arc::from(&*name),
                value,
            }]
        } else if contains_var(raw) {
            if longhands_of(&name).is_none() {
                return Err(input.new_custom_error(()));
            }
            vec![DeclaredValue::Pending {
                name: Arc::from(&*name),
                raw: Arc::from(raw),
                referrer: None,
            }]
        } else {
            input.reset(&start);
            input.parse_until_before(cssparser::Delimiter::Bang, |i| parse_property(&name, i))?
        };

        let important = input
            .try_parse(|i| {
                i.expect_delim('!')?;
                i.expect_ident_matching("important")
            })
            .is_ok();
        input.expect_exhausted()?;
        Ok(BodyItem::Declarations(
            values
                .into_iter()
                .map(|value| Declaration { value, important })
                .collect(),
        ))
    }
}

/// Nested rules (CSS Nesting, `&:hover { }`) inside a declaration block are
/// parsed as a unit and dropped, so the declarations after them survive.
/// Applying nested rules is a later phase.
impl<'i> QualifiedRuleParser<'i> for Body {
    type Prelude = ();
    type QualifiedRule = BodyItem;
    type Error = ();

    fn parse_prelude<'t>(&mut self, input: &mut Parser<'i, 't>) -> Result<(), ParseError<'i, ()>> {
        while input.next().is_ok() {}
        Ok(())
    }

    fn parse_block<'t>(
        &mut self,
        _prelude: (),
        _start: &ParserState,
        input: &mut Parser<'i, 't>,
    ) -> Result<BodyItem, ParseError<'i, ()>> {
        while input.next().is_ok() {}
        Ok(BodyItem::Declarations(Vec::new()))
    }
}

impl<'i> AtRuleParser<'i> for Body {
    type Prelude = ();
    type AtRule = BodyItem;
    type Error = ();
}

impl<'i> RuleBodyItemParser<'i, BodyItem, ()> for Body {
    fn parse_declarations(&self) -> bool {
        true
    }
    fn parse_qualified(&self) -> bool {
        true
    }
}

/// Body parser for at-rule blocks: rules only.
struct Nested<'a> {
    top: &'a mut TopLevel,
}

impl<'i> DeclarationParser<'i> for Nested<'_> {
    type Declaration = BodyItem;
    type Error = ();
}

impl<'i> QualifiedRuleParser<'i> for Nested<'_> {
    type Prelude = Selectors;
    type QualifiedRule = BodyItem;
    type Error = ();

    fn parse_prelude<'t>(&mut self, input: &mut Parser<'i, 't>) -> Result<Selectors, ParseError<'i, ()>> {
        parse_selectors(input).ok_or_else(|| input.new_custom_error(()))
    }

    fn parse_block<'t>(
        &mut self,
        prelude: Selectors,
        _start: &ParserState,
        input: &mut Parser<'i, 't>,
    ) -> Result<BodyItem, ParseError<'i, ()>> {
        Ok(BodyItem::Rule(Rule::Style(StyleRule {
            selectors: prelude,
            declarations: parse_declarations(input),
        })))
    }
}

impl<'i> AtRuleParser<'i> for Nested<'_> {
    type Prelude = AtPrelude;
    type AtRule = BodyItem;
    type Error = ();

    fn parse_prelude<'t>(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
    ) -> Result<AtPrelude, ParseError<'i, ()>> {
        <TopLevel as AtRuleParser<'i>>::parse_prelude(self.top, name, input)
    }

    fn rule_without_block(&mut self, prelude: AtPrelude, _start: &ParserState) -> Result<BodyItem, ()> {
        // Of the statements only `@layer a, b;` may be inside a block.
        match prelude {
            AtPrelude::Layer(names) if !names.is_empty() => Ok(BodyItem::Rule(Rule::Layer(LayerRule { names, rules: None }))),
            _ => Err(()),
        }
    }

    fn parse_block<'t>(
        &mut self,
        prelude: AtPrelude,
        start: &ParserState,
        input: &mut Parser<'i, 't>,
    ) -> Result<BodyItem, ParseError<'i, ()>> {
        match <TopLevel as AtRuleParser<'i>>::parse_block(self.top, prelude, start, input)? {
            Some(rule) => Ok(BodyItem::Rule(rule)),
            None => Err(input.new_custom_error(())),
        }
    }
}

impl<'i> RuleBodyItemParser<'i, BodyItem, ()> for Nested<'_> {
    fn parse_declarations(&self) -> bool {
        false
    }
    fn parse_qualified(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rules_and_skips_invalid() {
        let css = r#"
            @charset "utf-8";
            @import url("a.css") screen;
            p { color: red; margin: 0 auto; unknown: 1; width: red }
            .x:bogus { color: blue }
            @media (max-width: 500px) { p { color: green !important } }
            @font-face { font-family: x; src: url(x.woff) }
            h1, h2 { font-weight: bold }
            @layer base { div { display: block } }
            a { color: blue; &:hover { color: red } padding: 1px }
        "#;
        let sheet = Stylesheet::parse(css, Origin::Author);
        assert_eq!(sheet.imports.len(), 1);
        // Five style rules and the `@font-face` rule.
        assert_eq!(sheet.rule_count(), 6);
        // The `@import` is the first rule.
        assert!(matches!(&sheet.rules[0], Rule::Import(i) if &*i.href == "a.css" && i.media.text() == "screen"));
        assert!(matches!(&sheet.rules[3], Rule::FontFace(f) if &*f.family == "x"));
        let Rule::Style(p) = &sheet.rules[1] else { panic!() };
        // color + 4 margins; the unknown and invalid ones dropped
        assert_eq!(p.declarations.len(), 5);
        let Rule::Media(_, inner) = &sheet.rules[2] else { panic!() };
        let Rule::Style(green) = &inner[0] else { panic!() };
        assert!(green.declarations[0].important);
        let Rule::Style(a) = &sheet.rules[6] else { panic!() };
        // nested rule skipped, padding after it kept
        assert_eq!(a.declarations.len(), 5);
    }

    /// Every rule of a sheet is kept and serializes as the CSSOM says;
    /// `@import` and `@namespace` count only where they may stand.
    #[test]
    fn rules_are_kept_and_serialize() {
        let css = r#"
            @charset "utf-8";
            @layer base, theme;
            @import "a.css" layer(base) supports(display: grid) SCREEN and (MIN-WIDTH:10px);
            @namespace svg url(http://www.w3.org/2000/svg);
            a,b>c { COLOR: Red }
            @import "late.css";
            @namespace late "x";
            @media (min-width:1px) { @supports (display:nonsense) { p { color: red } } }
            @keyframes spin { from { opacity: 0 } 50%, TO { opacity: 1 !important; top: 0 } bogus { } }
            @font-face { font-family: "F"; src: url(f.woff) format('woff'); font-display: swap; bogus: 1 }
            @font-face { font-display: swap }
            @layer theme { i { color: blue } }
            @container side (MIN-WIDTH:10px) { q { color: red } }
            @property --x { syntax: '<length>'; inherits: false; initial-value: 0px }
            @page :first { margin: 1px }
            @starting-style { u { color: red } }
            @unknown x { y { } }
        "#;
        let sheet = Stylesheet::parse(css, Origin::Author);
        let texts: Vec<String> = sheet.rules.iter().map(Rule::css_text).collect();
        assert_eq!(
            texts,
            [
                "@layer base, theme;",
                "@import url(\"a.css\") layer(base) supports(display: grid) screen and (min-width: 10px);",
                "@namespace svg url(\"http://www.w3.org/2000/svg\");",
                "a, b > c { color: red; }",
                "@media (min-width: 1px) {\n  @supports (display:nonsense) {\n  p { color: red; }\n}\n}",
                "@keyframes spin {\n  0% { opacity: 0; }\n  50%, 100% { top: 0px; }\n}",
                "@font-face { font-family: \"F\"; src: url(\"f.woff\") format(\"woff\"); font-display: swap; }",
                "@font-face { font-display: swap; }",
                "@layer theme {\n  i { color: blue; }\n}",
                "@container side (min-width: 10px) {\n  q { color: red; }\n}",
                "@property --x { syntax: \"<length>\"; inherits: false; initial-value: 0px; }",
                "@page :first { margin: 1px; }",
                "@starting-style {\n  u { color: red; }\n}",
            ]
        );
        assert_eq!(sheet.imports.len(), 1, "the late import is not one");
        // The cascade reads what it read before: the unsupported block's
        // rule and the container's are not applied.
        assert_eq!(sheet.rule_count(), 3);
        // One rule from text.
        assert!(parse_rule("a { color: red }", None, None).is_some());
        assert!(parse_rule("a { color: red } b { }", None, None).is_none() && parse_rule("a {", None, None).is_some());
        assert!(parse_rule("", None, None).is_none() && parse_rule("@bogus;", None, None).is_none());
        assert_eq!(parse_keyframe_selector("FROM, 20%"), Some(vec![0.0, 20.0]));
        assert!(parse_keyframe_selector("120%").is_none() && parse_keyframe_rule("to { top: 0 }").is_some());
    }

    /// "Working sites first" line 6d: `@supports` applies its block when
    /// the condition holds, by the engine's own parsers.
    #[test]
    fn supports_blocks_apply_when_their_condition_holds() {
        let holds = |cond: &str| Stylesheet::parse(&format!("@supports {cond} {{ p {{ color: red }} }}"), Origin::Author).rule_count() == 1;
        assert!(holds("(-webkit-mask-image:none) or (mask-image:none)"), "Wikipedia's icons");
        assert!(!holds("not ((-webkit-mask-image:none) or (mask-image:none))"), "and its fallback");
        assert!(holds("(display: grid) and (not (display: nonsense))"));
        assert!(!holds("(display: nonsense)"));
        assert!(!holds("(no-such-property: 1px)"));
        assert!(holds("(--anything: whatever value)"));
        assert!(holds("(color: var(--x))"), "var() is valid at parse time");
        assert!(holds("((color: red))"));
        assert!(holds("selector(a > b:hover)"));
        assert!(!holds("selector(a >>> b)"));
        assert!(holds("font-format(woff2)") && !holds("font-tech(color-COLRv1)"));
        assert!(!holds("(a: b) and (c: d) or (e: f)"), "and with or needs parentheses");
        assert!(!holds("unknown-function(x)"), "general-enclosed is false");
        assert!(!holds("garbage"));
        // `selector()` takes one complex selector and forgives nothing in
        // it (WPT `CSS-supports-L4`); a style rule's `:is()` still does.
        assert!(holds("selector(:is(a, b) > c)"), "a comma inside :is() is not a list");
        assert!(!holds("selector(a, b)"));
        assert!(!holds("selector(:is(:foo))") && !holds("selector(:where(:foo, div))") && !holds("selector(:has(:foo))"));
        assert!(!holds("selector(:nth-child(2n + 3 of :foo))") && !holds("selector()"));
        assert_eq!(Stylesheet::parse(":is(:foo, p) { color: red }", Origin::Author).rule_count(), 1);
        // `font-format()` and `font-tech()` take one keyword, never a
        // string or a list (WPT `CSS-supports-L5`).
        assert!(holds("font-format(opentype)") && holds("font-format(WOFF2)") && !holds("font-format('opentype')"));
        assert!(!holds("font-format(opentype, truetype)") && !holds("font-format(xyzzy)") && !holds("font-format()"));
        assert!(holds("font-tech(features-opentype)") && holds("font-tech(variations)") && !holds("font-tech(feature-opentype)"));
        assert!(!holds("font-tech(features-opentype, variations)") && !holds("font-tech('features-opentype')"));
        // `CSS.supports`: a condition or a bare declaration; a property
        // with a value.
        assert!(supports_condition_text("color: red") && supports_condition_text("(color: red) and (color: blue)"));
        assert!(supports_condition_text("not (foobar)") && !supports_condition_text("width: blah") && !supports_condition_text(""));
        assert!(supports_property_value("COLOR", "red") && supports_property_value("--x", "anything"));
        assert!(!supports_property_value(" color", "red") && !supports_property_value("width", "5px !important"));
        assert!(!supports_property_value("width", "5px; color: red") && !supports_property_value("color", "var(--x); width: 1px"));
        // Nested in @media, and @import's supports().
        assert_eq!(Stylesheet::parse("@media all { @supports (display: flex) { p { color: red } } }", Origin::Author).rule_count(), 1);
        let s = Stylesheet::parse("@import url(a.css) supports(display: grid); @import url(b.css) supports(display: nonsense);", Origin::Author);
        assert_eq!(s.imports.iter().map(|(u, _)| u.as_str()).collect::<Vec<_>>(), ["a.css"]);
    }

    #[test]
    fn probe_each_snippet() {
        let cases = [
            ("p { color: red } h1 { color: blue }", 2),
            ("p { color: red; width: red } h1 { color: blue }", 2),
            ("p { color: red } .x:bogus { color: blue } h1 { color: blue }", 2),
            ("@media (max-width: 500px) { p { color: green } } h1 { color: blue }", 2),
            ("@font-face { font-family: x } h1 { color: blue }", 1),
            ("@layer base { div { display: block } } h1 { color: blue }", 2),
            ("@charset \"utf-8\"; h1 { color: blue }", 1),
            ("@import url(\"a.css\") screen; h1 { color: blue }", 1),
        ];
        for (css, expected) in cases {
            let sheet = Stylesheet::parse(css, Origin::Author);
            assert_eq!(sheet.rule_count(), expected, "css: {css}");
        }
    }

    #[test]
    fn declarations_after_errors_survive() {
        // A bad value, an unknown property, and a nested rule each end
        // cleanly and the next declaration is still parsed.
        let d = parse_declaration_block("width: red; color: red; zzz: 1; margin: 0 auto; &:hover { color: blue } padding: 1px");
        assert_eq!(d.len(), 1 + 4 + 4);
    }

    #[test]
    fn style_attribute() {
        let d = parse_declaration_block("color: red; ; display:none !important; bad");
        assert_eq!(d.len(), 2);
        assert!(d[1].important);
    }

    #[test]
    fn garbage_does_not_panic() {
        for css in ["{", "}", "@media {", "p { color: ", "@import", "a{b:c{d:e}}", "\u{0}\u{ffff}", ";;;;;;"] {
            let _ = Stylesheet::parse(css, Origin::Author);
        }
    }
}
