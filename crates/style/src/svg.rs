//! The SVG painting properties (SVG 2 §13 and CSS Fill and Stroke):
//! `fill`, `stroke` and their companions, `stop-color`, `stop-opacity`,
//! `text-anchor`. They cascade and inherit as every other property, on
//! every element (an HTML ancestor's `fill` reaches an inline `<svg>`);
//! the painter hands their computed values to the SVG renderer.

use std::sync::Arc;

use cssparser::{Parser, Token};

use crate::ParseErr;
use crate::values::{Color, ComputedLp, Length, LengthPercentage, Rgba, css_number, parse_color, parse_length_percentage};

/// The fallback of a `url()` paint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PaintFallback<C> {
    None,
    Color(C),
}

/// `fill` / `stroke` as written.
#[derive(Debug, Clone, PartialEq)]
pub enum SvgPaintValue {
    None,
    Color(Color),
    Url(Arc<str>, Option<PaintFallback<Color>>),
    ContextFill,
    ContextStroke,
}

/// `fill` / `stroke`, computed: `currentcolor` stays (a child inherits
/// the keyword and resolves it against its own `color`).
#[derive(Debug, Clone, PartialEq)]
pub enum SvgPaint {
    None,
    CurrentColor,
    Color(Rgba),
    Url(Arc<str>, Option<PaintFallback<Rgba>>),
    ContextFill,
    ContextStroke,
}

impl SvgPaintValue {
    pub fn computed(&self, current: Rgba) -> SvgPaint {
        match self {
            SvgPaintValue::None => SvgPaint::None,
            SvgPaintValue::Color(Color::CurrentColor) => SvgPaint::CurrentColor,
            SvgPaintValue::Color(c) => SvgPaint::Color(c.resolve(current)),
            SvgPaintValue::Url(u, f) => SvgPaint::Url(
                u.clone(),
                f.map(|f| match f {
                    PaintFallback::None => PaintFallback::None,
                    PaintFallback::Color(c) => PaintFallback::Color(c.resolve(current)),
                }),
            ),
            SvgPaintValue::ContextFill => SvgPaint::ContextFill,
            SvgPaintValue::ContextStroke => SvgPaint::ContextStroke,
        }
    }

    pub fn to_css(&self) -> String {
        match self {
            SvgPaintValue::None => "none".to_owned(),
            SvgPaintValue::Color(c) => c.to_css(),
            SvgPaintValue::Url(u, f) => {
                let url = crate::properties::css_url(u);
                match f {
                    None => url,
                    Some(PaintFallback::None) => format!("{url} none"),
                    Some(PaintFallback::Color(c)) => format!("{url} {}", c.to_css()),
                }
            }
            SvgPaintValue::ContextFill => "context-fill".to_owned(),
            SvgPaintValue::ContextStroke => "context-stroke".to_owned(),
        }
    }
}

impl SvgPaint {
    /// The resolved value, `currentcolor` as the element's `color`.
    pub fn to_css(&self, current: Rgba) -> String {
        match self {
            SvgPaint::None => "none".to_owned(),
            SvgPaint::CurrentColor => current.to_css(),
            SvgPaint::Color(c) => c.to_css(),
            SvgPaint::Url(u, f) => {
                let url = crate::properties::css_url(u);
                match f {
                    None => url,
                    Some(PaintFallback::None) => format!("{url} none"),
                    Some(PaintFallback::Color(c)) => format!("{url} {}", c.to_css()),
                }
            }
            SvgPaint::ContextFill => "context-fill".to_owned(),
            SvgPaint::ContextStroke => "context-stroke".to_owned(),
        }
    }
}

macro_rules! keywords {
    ($(#[$m:meta])* $name:ident { $first:ident => $first_text:literal $(, $variant:ident => $text:literal)* $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
        pub enum $name { #[default] $first $(, $variant)* }

        impl $name {
            pub fn keyword(self) -> &'static str {
                match self { $name::$first => $first_text $(, $name::$variant => $text)* }
            }

            pub fn parse<'i>(input: &mut Parser<'i, '_>) -> Result<Self, ParseErr<'i>> {
                let location = input.current_source_location();
                let ident = input.expect_ident()?.clone();
                if ident.eq_ignore_ascii_case($first_text) { return Ok($name::$first); }
                $(if ident.eq_ignore_ascii_case($text) { return Ok($name::$variant); })*
                Err(location.new_unexpected_token_error(Token::Ident(ident)))
            }
        }
    };
}

keywords!(
    /// `fill-rule` / `clip-rule`.
    FillRule { NonZero => "nonzero", EvenOdd => "evenodd" }
);
keywords!(
    /// `stroke-linecap`.
    StrokeLinecap { Butt => "butt", Round => "round", Square => "square" }
);
keywords!(
    /// `stroke-linejoin`.
    StrokeLinejoin { Miter => "miter", MiterClip => "miter-clip", Round => "round", Bevel => "bevel", Arcs => "arcs" }
);
keywords!(
    /// `text-anchor`.
    TextAnchor { Start => "start", Middle => "middle", End => "end" }
);

/// `stroke-dasharray` as written: `none` is the empty list.
#[derive(Debug, Clone, PartialEq)]
pub struct DashArray(pub Vec<LengthPercentage>);

/// The computed SVG painting properties of an element, shared by every
/// element that has the same ones (nearly all: the initial values).
#[derive(Debug, Clone, PartialEq)]
pub struct SvgStyle {
    pub fill: SvgPaint,
    pub stroke: SvgPaint,
    pub fill_opacity: f32,
    pub stroke_opacity: f32,
    pub stroke_width: ComputedLp,
    pub fill_rule: FillRule,
    pub clip_rule: FillRule,
    pub stroke_linecap: StrokeLinecap,
    pub stroke_linejoin: StrokeLinejoin,
    pub stroke_miterlimit: f32,
    pub stroke_dasharray: Arc<[ComputedLp]>,
    pub stroke_dashoffset: ComputedLp,
    pub text_anchor: TextAnchor,
    /// Not inherited.
    pub stop_color: Rgba,
    /// Not inherited.
    pub stop_opacity: f32,
}

impl Default for SvgStyle {
    fn default() -> Self {
        Self {
            fill: SvgPaint::Color(Rgba::BLACK),
            stroke: SvgPaint::None,
            fill_opacity: 1.0,
            stroke_opacity: 1.0,
            stroke_width: ComputedLp::Px(1.0),
            fill_rule: FillRule::NonZero,
            clip_rule: FillRule::NonZero,
            stroke_linecap: StrokeLinecap::Butt,
            stroke_linejoin: StrokeLinejoin::Miter,
            stroke_miterlimit: 4.0,
            stroke_dasharray: Arc::from(Vec::new()),
            stroke_dashoffset: ComputedLp::Px(0.0),
            text_anchor: TextAnchor::Start,
            stop_color: Rgba::BLACK,
            stop_opacity: 1.0,
        }
    }
}

impl SvgStyle {
    /// The initial values, one allocation for every style that has them.
    pub fn initial() -> Arc<SvgStyle> {
        static INITIAL: std::sync::OnceLock<Arc<SvgStyle>> = std::sync::OnceLock::new();
        INITIAL.get_or_init(|| Arc::new(SvgStyle::default())).clone()
    }

    /// What a child inherits: everything but the stop properties.
    pub fn inherited(this: &Arc<SvgStyle>) -> Arc<SvgStyle> {
        if this.stop_color == Rgba::BLACK && this.stop_opacity == 1.0 {
            return this.clone();
        }
        Arc::new(SvgStyle { stop_color: Rgba::BLACK, stop_opacity: 1.0, ..SvgStyle::clone(this) })
    }
}

/// `<paint>`: `none | <color> | <url> [none | <color>]? | context-fill |
/// context-stroke`.
pub fn parse_paint<'i>(input: &mut Parser<'i, '_>) -> Result<SvgPaintValue, ParseErr<'i>> {
    if let Ok(url) = input.try_parse(|i| i.expect_url()) {
        let fallback = input
            .try_parse(|i| {
                if i.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
                    return Ok::<_, ParseErr<'i>>(PaintFallback::None);
                }
                Ok(PaintFallback::Color(parse_color(i)?))
            })
            .ok();
        return Ok(SvgPaintValue::Url(Arc::from(&*url), fallback));
    }
    if let Ok(v) = input.try_parse(|i| {
        let location = i.current_source_location();
        let ident = i.expect_ident()?.clone();
        if ident.eq_ignore_ascii_case("none") {
            Ok::<_, ParseErr<'i>>(SvgPaintValue::None)
        } else if ident.eq_ignore_ascii_case("context-fill") {
            Ok(SvgPaintValue::ContextFill)
        } else if ident.eq_ignore_ascii_case("context-stroke") {
            Ok(SvgPaintValue::ContextStroke)
        } else {
            Err(location.new_unexpected_token_error(Token::Ident(ident)))
        }
    }) {
        return Ok(v);
    }
    Ok(SvgPaintValue::Color(parse_color(input)?))
}

/// `<length-percentage> | <number>` (a number is user units: pixels).
pub fn parse_length_percentage_or_number<'i>(input: &mut Parser<'i, '_>) -> Result<LengthPercentage, ParseErr<'i>> {
    if let Ok(n) = input.try_parse(|i| i.expect_number()) {
        return Ok(LengthPercentage::Length(Length::Px(n)));
    }
    parse_length_percentage(input)
}

/// `none | [<length-percentage> | <number>]#*` (commas and/or spaces).
pub fn parse_dasharray<'i>(input: &mut Parser<'i, '_>) -> Result<DashArray, ParseErr<'i>> {
    if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
        return Ok(DashArray(Vec::new()));
    }
    let mut out = vec![parse_length_percentage_or_number(input)?];
    loop {
        let _ = input.try_parse(|i| i.expect_comma());
        match input.try_parse(parse_length_percentage_or_number) {
            Ok(v) => out.push(v),
            Err(_) => break,
        }
    }
    Ok(DashArray(out))
}

/// `stroke-miterlimit`: a number, at least 1.
pub fn parse_miterlimit<'i>(input: &mut Parser<'i, '_>) -> Result<f32, ParseErr<'i>> {
    let location = input.current_source_location();
    let n = input.expect_number()?;
    if n < 1.0 {
        return Err(location.new_custom_error(()));
    }
    Ok(n)
}

pub fn dasharray_css(list: &[String]) -> String {
    if list.is_empty() { "none".to_owned() } else { list.join(", ") }
}

pub fn miterlimit_css(v: f32) -> String {
    css_number(v)
}

/// The presentation attributes of SVG elements that are properties here
/// (SVG 2 §6.6: an attribute of the property's name, parsed as its value,
/// with numbers allowed where lengths are).
pub const PRESENTATION_ATTRIBUTES: &[&str] = &[
    "fill",
    "stroke",
    "fill-opacity",
    "stroke-opacity",
    "stroke-width",
    "fill-rule",
    "clip-rule",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-dasharray",
    "stroke-dashoffset",
    "stop-color",
    "stop-opacity",
    "text-anchor",
    "color",
    "opacity",
    "display",
    "visibility",
    "font-family",
    "font-size",
    "font-style",
    "font-weight",
    "font-variant",
    "font-stretch",
    "letter-spacing",
    "word-spacing",
    "text-decoration",
    "direction",
    "unicode-bidi",
    "cursor",
    "pointer-events",
    "overflow",
];

/// Presentation attributes whose value may be a bare number where the
/// property takes a length.
pub const NUMBER_AS_LENGTH: &[&str] = &["font-size", "letter-spacing", "word-spacing"];
