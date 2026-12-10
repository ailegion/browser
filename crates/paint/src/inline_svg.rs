//! Inline `<svg>`: the element's subtree written out as an SVG document
//! for the size its box got, which `decode_svg` (usvg, vello_svg) turns
//! into a drawing, as it does an SVG image's.
//!
//! The cascade is the page's: every property the style engine computes
//! for an SVG element (`fill`, `stroke` and their companions, `color`,
//! `opacity`, `display`, `visibility`, the font) is written as the
//! element's attribute from its computed style, so page style sheets,
//! `style` attributes, `var()` and what an HTML ancestor hands down all
//! take part. The geometry (`d`, `x`, `transform`, `viewBox`, ...) and
//! everything else stays as the attributes say.

use std::fmt::Write as _;

use browser_dom::{Document, NodeId, NodeKind};
use browser_style::{ComputedStyle, Display, PaintFallback, Rgba, StyleMap, SvgPaint, Visibility};

const SVG: &str = "http://www.w3.org/2000/svg";
const XLINK: &str = "http://www.w3.org/1999/xlink";
const XML: &str = "http://www.w3.org/XML/1998/namespace";

/// The attributes written from the computed style instead.
fn from_style(name: &str) -> bool {
    matches!(
        name,
        "style"
            | "fill"
            | "stroke"
            | "fill-opacity"
            | "stroke-opacity"
            | "stroke-width"
            | "fill-rule"
            | "clip-rule"
            | "stroke-linecap"
            | "stroke-linejoin"
            | "stroke-miterlimit"
            | "stroke-dasharray"
            | "stroke-dashoffset"
            | "stop-color"
            | "stop-opacity"
            | "text-anchor"
            | "color"
            | "opacity"
            | "display"
            | "visibility"
            | "font-family"
            | "font-size"
            | "font-style"
            | "font-weight"
    )
}

fn escape(out: &mut String, text: &str, attribute: bool) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
}

fn attr(out: &mut String, name: &str, value: &str) {
    let _ = write!(out, " {name}=\"");
    escape(out, value, true);
    out.push('"');
}

fn number(v: f32) -> String {
    browser_style::css_number(v)
}

/// A color as SVG takes it (`rgb()` and an opacity apart).
fn color(c: Rgba) -> (String, f32) {
    let [r, g, b, _] = c.to_rgba8();
    (format!("rgb({r},{g},{b})"), c.a.clamp(0.0, 1.0))
}

/// `fill` / `stroke`: the paint and the opacity its color's alpha adds.
fn paint(p: &SvgPaint, current: Rgba) -> (String, f32) {
    match p {
        SvgPaint::None => ("none".to_owned(), 1.0),
        SvgPaint::CurrentColor => color(current),
        SvgPaint::Color(c) => color(*c),
        SvgPaint::Url(u, fallback) => {
            let mut s = format!("url({u})");
            match fallback {
                None => {}
                Some(PaintFallback::None) => s.push_str(" none"),
                Some(PaintFallback::Color(c)) => {
                    let _ = write!(s, " {}", color(*c).0);
                }
            }
            (s, 1.0)
        }
        SvgPaint::ContextFill => ("context-fill".to_owned(), 1.0),
        SvgPaint::ContextStroke => ("context-stroke".to_owned(), 1.0),
    }
}

/// A length as SVG user units; a percentage stays one.
fn length(v: browser_style::ComputedLp) -> String {
    match v {
        browser_style::ComputedLp::Px(px) => number(px),
        browser_style::ComputedLp::Percent(p) => format!("{}%", number(p)),
        // A math function with a percentage: its length part.
        browser_style::ComputedLp::Calc(h) => number(h.resolve(0.0)),
    }
}

/// The properties of `style` as attributes: all of them on the outermost
/// element (`parent` none), else those that differ from the parent's
/// (the inherited ones) or from the initial value (the others).
fn style_attributes(out: &mut String, style: &ComputedStyle, parent: Option<&ComputedStyle>) {
    let s = &style.svg;
    let p = parent.map(|p| &p.svg);
    let fill = paint(&s.fill, style.color);
    let stroke = paint(&s.stroke, style.color);
    let parent_fill = parent.map(|p| paint(&p.svg.fill, p.color));
    let parent_stroke = parent.map(|p| paint(&p.svg.stroke, p.color));
    let fill_opacity = s.fill_opacity * fill.1;
    let stroke_opacity = s.stroke_opacity * stroke.1;
    if parent_fill.as_ref().is_none_or(|p| p.0 != fill.0) {
        attr(out, "fill", &fill.0);
    }
    if parent_stroke.as_ref().is_none_or(|p| p.0 != stroke.0) {
        attr(out, "stroke", &stroke.0);
    }
    if parent.zip(parent_fill).is_none_or(|(p, pf)| p.svg.fill_opacity * pf.1 != fill_opacity) {
        attr(out, "fill-opacity", &number(fill_opacity));
    }
    if parent.zip(parent_stroke).is_none_or(|(p, ps)| p.svg.stroke_opacity * ps.1 != stroke_opacity) {
        attr(out, "stroke-opacity", &number(stroke_opacity));
    }
    if p.is_none_or(|p| p.stroke_width != s.stroke_width) {
        attr(out, "stroke-width", &length(s.stroke_width));
    }
    if p.is_none_or(|p| p.fill_rule != s.fill_rule) {
        attr(out, "fill-rule", s.fill_rule.keyword());
    }
    if p.is_none_or(|p| p.clip_rule != s.clip_rule) {
        attr(out, "clip-rule", s.clip_rule.keyword());
    }
    if p.is_none_or(|p| p.stroke_linecap != s.stroke_linecap) {
        attr(out, "stroke-linecap", s.stroke_linecap.keyword());
    }
    if p.is_none_or(|p| p.stroke_linejoin != s.stroke_linejoin) {
        attr(out, "stroke-linejoin", s.stroke_linejoin.keyword());
    }
    if p.is_none_or(|p| p.stroke_miterlimit != s.stroke_miterlimit) {
        attr(out, "stroke-miterlimit", &number(s.stroke_miterlimit));
    }
    if p.is_none_or(|p| p.stroke_dasharray != s.stroke_dasharray) {
        let list: Vec<String> = s.stroke_dasharray.iter().map(|l| length(*l)).collect();
        let list = if list.is_empty() { "none".to_owned() } else { list.join(",") };
        attr(out, "stroke-dasharray", &list);
    }
    if p.is_none_or(|p| p.stroke_dashoffset != s.stroke_dashoffset) {
        attr(out, "stroke-dashoffset", &length(s.stroke_dashoffset));
    }
    if p.is_none_or(|p| p.text_anchor != s.text_anchor) {
        attr(out, "text-anchor", s.text_anchor.keyword());
    }
    if s.stop_color != Rgba::BLACK || s.stop_opacity != 1.0 {
        let (c, a) = color(s.stop_color);
        attr(out, "stop-color", &c);
        attr(out, "stop-opacity", &number(a * s.stop_opacity));
    }
    if parent.is_none_or(|p| p.color != style.color) {
        attr(out, "color", &color(style.color).0);
    }
    // The outermost element's own opacity is its box's (the painter's).
    if parent.is_some() && style.opacity != 1.0 {
        attr(out, "opacity", &number(style.opacity));
    }
    if parent.is_none_or(|p| p.visibility != style.visibility) {
        attr(
            out,
            "visibility",
            match style.visibility {
                Visibility::Visible => "visible",
                Visibility::Hidden => "hidden",
                Visibility::Collapse => "collapse",
            },
        );
    }
    if parent.is_none_or(|p| p.font_family != style.font_family) {
        attr(out, "font-family", &style.font_family);
    }
    if parent.is_none_or(|p| p.font_size != style.font_size) {
        attr(out, "font-size", &number(style.font_size));
    }
    if parent.is_none_or(|p| p.font_weight != style.font_weight) {
        attr(out, "font-weight", &style.font_weight.to_string());
    }
    if parent.is_none_or(|p| p.font_style != style.font_style) {
        attr(out, "font-style", style.font_style.keyword());
    }
}

fn element(out: &mut String, doc: &Document, styles: &StyleMap, id: NodeId, parent: Option<&ComputedStyle>, size: Option<(f32, f32)>, depth: usize) {
    let Some(e) = doc.element(id) else { return };
    if &*e.name.ns != SVG || depth > 512 {
        return;
    }
    let local = &*e.name.local;
    // What draws nothing, and scripts.
    if matches!(local, "title" | "desc" | "metadata" | "script" | "foreignObject") {
        return;
    }
    let style = styles.get(id).map(|s| &**s);
    if parent.is_some() && style.is_some_and(|s| s.display == Display::None) {
        return;
    }
    let _ = write!(out, "<{local}");
    if let Some((w, h)) = size {
        let _ = write!(out, " xmlns=\"{SVG}\" xmlns:xlink=\"{XLINK}\" width=\"{}\" height=\"{}\"", number(w), number(h));
    }
    for a in &e.attrs {
        let name = &*a.name.local;
        let xlink = &*a.name.ns == XLINK;
        let xml = &*a.name.ns == XML;
        if a.name.prefix.as_deref() == Some("xmlns") || name == "xmlns" || &*a.name.ns == "http://www.w3.org/2000/xmlns/" {
            continue;
        }
        // Another namespace's attribute.
        if !xlink && !xml && !a.name.ns.is_empty() {
            continue;
        }
        if !xlink && (from_style(name) && style.is_some() || size.is_some() && matches!(name, "width" | "height" | "x" | "y")) {
            continue;
        }
        // Names that are not XML names cannot be written.
        if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')) || name.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '.') {
            continue;
        }
        out.push(' ');
        if xlink {
            out.push_str("xlink:");
        } else if xml {
            out.push_str("xml:");
        }
        out.push_str(name);
        out.push_str("=\"");
        escape(out, &a.value, true);
        out.push('"');
    }
    if let Some(style) = style {
        style_attributes(out, style, parent);
    }
    out.push('>');
    let raw = local == "style";
    for child in doc.children(id) {
        match &doc.get(child).kind {
            NodeKind::Text(t) => {
                if raw {
                    // A style sheet inside the SVG: its text as it is, in
                    // a CDATA section.
                    out.push_str("<![CDATA[");
                    out.push_str(&t.replace("]]>", "]]]]><![CDATA[>"));
                    out.push_str("]]>");
                } else {
                    escape(out, t, false);
                }
            }
            NodeKind::Element(_) => element(out, doc, styles, child, style.or(parent), None, depth + 1),
            _ => {}
        }
    }
    let _ = write!(out, "</{local}>");
}

/// What was drawn for each inline `<svg>`: its document's hash.
pub type InlineSvgs = std::collections::HashMap<NodeId, u64>;

/// The name of the image of the inline `<svg>` element `id` (the layout's
/// box names it so too).
pub fn inline_svg_url(id: NodeId) -> Option<url::Url> {
    url::Url::parse(&format!("inline-svg:{}", browser_dom::node_key(id))).ok()
}

/// Draw the inline `<svg>` boxes of `tree`, each for its content box's
/// size, into `images`; one whose document is what `drawn` has is kept.
/// To call when the tree, a style or the layout changed.
pub fn refresh_inline_svgs(doc: &Document, styles: &StyleMap, tree: &browser_layout::LayoutTree, images: &mut crate::ImageStore, drawn: &mut InlineSvgs) {
    use std::hash::{Hash as _, Hasher as _};
    let mut seen: Vec<NodeId> = Vec::new();
    let mut boxes: Vec<(NodeId, f32, f32)> = Vec::new();
    tree.root.walk(&mut |f| {
        if let (browser_layout::FragmentContent::Image(browser_layout::ImageSource::Url(u)), Some(node)) = (&f.content, f.node)
            && u.scheme() == "inline-svg"
        {
            let content = crate::content_box(&f.rect, &f.style);
            boxes.push((node, content.width, content.height));
        }
    });
    for (node, w, h) in boxes {
        // A box in several fragments is drawn once (for the first).
        if seen.contains(&node) {
            continue;
        }
        seen.push(node);
        let Some(url) = inline_svg_url(node) else { continue };
        let Some(markup) = inline_svg_markup(doc, styles, node, w, h) else {
            if drawn.remove(&node).is_some() {
                images.remove(&url);
            }
            continue;
        };
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        markup.hash(&mut hasher);
        let hash = hasher.finish();
        if drawn.get(&node) == Some(&hash) {
            continue;
        }
        drawn.insert(node, hash);        match crate::decode_svg(markup.as_bytes()) {
            Some(svg) => images.insert_svg(url, svg),
            None => images.remove(&url),
        }
    }
    drawn.retain(|node, _| {
        let keep = seen.contains(node);
        if !keep && let Some(url) = inline_svg_url(*node) {
            images.remove(&url);
        }
        keep
    });
}

/// The SVG document for the inline `<svg>` element `root`, drawn in a
/// viewport `width` by `height` CSS pixels (its content box).
pub fn inline_svg_markup(doc: &Document, styles: &StyleMap, root: NodeId, width: f32, height: f32) -> Option<String> {
    let e = doc.element(root)?;
    if &*e.name.ns != SVG || &*e.name.local != "svg" || !(width > 0.0 && height > 0.0) {
        return None;
    }
    let mut out = String::new();
    element(&mut out, doc, styles, root, None, Some((width, height)), 0);
    Some(out)
}
