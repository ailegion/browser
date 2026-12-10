//! The cascade: collect matching declarations per element, order them, and
//! compute styles for the whole document.

use std::collections::HashMap;
use std::sync::Arc;

use browser_dom::{Document, NodeId};
use html5ever::LocalName;
use selectors::context::{
    MatchingContext, MatchingForInvalidation, MatchingMode, NeedsSelectorFlags, QuirksMode,
    SelectorCaches,
};
use selectors::matching::matches_selector;
use selectors::parser::{Combinator, Component};
use slotmap::SecondaryMap;

use crate::computed::{ComputedStyle, DeclaredValues, PseudoStyles, Viewport, compute};
use crate::content::ComputedContent;
use crate::custom::{expand_pending, resolve_customs};
use crate::properties::{CustomValue, Declaration, DeclaredValue};
use crate::selector_impl::{BrowserSelectors, ElementRef, PseudoClass, PseudoElement};
use crate::state::{
    ElementStates, Feature, InteractionDeps, MutationRule, NO_STATES, Reach, Scope, StateKind, StateRule, SubjectKey, SubjectKeys,
};
use crate::stylesheet::{Origin, Rule, StyleRule, Stylesheet, parse_declaration_block};

/// Computed style per element. Text nodes have no entry; use the parent's.
pub type StyleMap = SecondaryMap<NodeId, Arc<ComputedStyle>>;

/// The set of stylesheets in effect for a document, in cascade order.
#[derive(Debug, Default, Clone)]
pub struct Stylist {
    sheets: Vec<Arc<Stylesheet>>,
}

impl Stylist {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_sheet(&mut self, sheet: Arc<Stylesheet>) {
        self.sheets.push(sheet);
    }

    pub fn clear_author_sheets(&mut self) {
        self.sheets.retain(|s| s.origin == Origin::UserAgent);
    }

    pub fn sheets(&self) -> &[Arc<Stylesheet>] {
        &self.sheets
    }

    /// Rules that apply under this viewport, in source order, flattened.
    fn active_rules<'a>(&'a self, viewport: &Viewport) -> Vec<(Origin, &'a StyleRule)> {
        fn walk<'a>(rules: &'a [Rule], origin: Origin, vp: &Viewport, out: &mut Vec<(Origin, &'a StyleRule)>) {
            for r in rules {
                match r {
                    Rule::Style(s) => out.push((origin, s)),
                    Rule::Media(q, inner) => {
                        if q.evaluate(vp) {
                            walk(inner, origin, vp, out);
                        }
                    }
                    // A holding `@supports`, a `@layer` block.
                    other => {
                        if let Some(inner) = other.applied_children() {
                            walk(inner, origin, vp, out);
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        for sheet in &self.sheets {
            walk(&sheet.rules, sheet.origin, viewport, &mut out);
        }
        out
    }

    /// The `@font-face` rules in effect under this viewport, in source
    /// order (those in a `@media` block whose query matches).
    pub fn font_faces(&self, viewport: &Viewport) -> Vec<Arc<crate::fontface::FontFaceRule>> {
        fn walk(rules: &[Rule], vp: &Viewport, out: &mut Vec<Arc<crate::fontface::FontFaceRule>>) {
            for r in rules {
                match r {
                    Rule::FontFace(f) => out.push(f.clone()),
                    Rule::Media(q, inner) => {
                        if q.evaluate(vp) {
                            walk(inner, vp, out);
                        }
                    }
                    other => {
                        if let Some(inner) = other.applied_children() {
                            walk(inner, vp, out);
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        for sheet in &self.sheets {
            walk(&sheet.rules, viewport, &mut out);
        }
        out
    }
}

/// Selectors bucketed by their rightmost compound so that an element only
/// tests the selectors that could possibly match it. Entries are
/// `(rule index, selector index)`; each selector lands in exactly one bucket.
struct RuleIndex<'a> {
    rules: Vec<(Origin, &'a StyleRule)>,
    universal: Vec<(u32, u32)>,
    by_id: HashMap<LocalName, Vec<(u32, u32)>>,
    by_class: HashMap<LocalName, Vec<(u32, u32)>>,
    by_tag: HashMap<LocalName, Vec<(u32, u32)>>,
}

impl<'a> RuleIndex<'a> {
    /// The index of the selectors whose pseudo-element is `pseudo` (none:
    /// the element itself), bucketed by the element's compound.
    fn build(rules: Vec<(Origin, &'a StyleRule)>, pseudo: Option<PseudoElement>) -> Self {
        use selectors::parser::Component;
        let mut index = RuleIndex {
            rules: Vec::new(),
            universal: Vec::new(),
            by_id: HashMap::new(),
            by_class: HashMap::new(),
            by_tag: HashMap::new(),
        };
        for (ri, (_, rule)) in rules.iter().enumerate() {
            for (si, selector) in rule.selectors.slice().iter().enumerate() {
                if selector.pseudo_element() != pseudo.as_ref() {
                    continue;
                }
                let key = (ri as u32, si as u32);
                let mut id = None;
                let mut class = None;
                let mut tag = None;
                let mut iter = selector.iter();
                let mut scan = |iter: &mut selectors::parser::SelectorIter<'_, BrowserSelectors>| {
                    for component in iter {
                        match component {
                            Component::ID(i) => id = Some(i.0.clone()),
                            Component::Class(c) if class.is_none() => class = Some(c.0.clone()),
                            Component::LocalName(ln) => tag = Some(ln.lower_name.0.clone()),
                            _ => {}
                        }
                    }
                };
                scan(&mut iter);
                // A pseudo-element's compound comes first; the element's
                // is the one after the pseudo-element combinator.
                if pseudo.is_some() && iter.next_sequence() == Some(Combinator::PseudoElement) {
                    scan(&mut iter);
                }
                if let Some(id) = id {
                    index.by_id.entry(id).or_default().push(key);
                } else if let Some(class) = class {
                    index.by_class.entry(class).or_default().push(key);
                } else if let Some(tag) = tag {
                    index.by_tag.entry(tag).or_default().push(key);
                } else {
                    index.universal.push(key);
                }
            }
        }
        index.rules = rules;
        index
    }

    /// Candidate selectors for an element, in source order.
    fn candidates(&self, element: &browser_dom::Element, out: &mut Vec<(u32, u32)>) {
        out.clear();
        out.extend_from_slice(&self.universal);
        if let Some(v) = self.by_tag.get(&element.name.local) {
            out.extend_from_slice(v);
        }
        if let Some(id) = element.id()
            && let Some(v) = self.by_id.get(&LocalName::from(id))
        {
            out.extend_from_slice(v);
        }
        for class in element.classes() {
            if let Some(v) = self.by_class.get(&LocalName::from(class)) {
                out.extend_from_slice(v);
            }
        }
        out.sort_unstable();
    }
}

/// Cascade level, ascending precedence.
fn level(origin: Origin, important: bool) -> u8 {
    match (origin, important) {
        (Origin::UserAgent, false) => 0,
        (Origin::Author, false) => 1,
        (Origin::Author, true) => 2,
        (Origin::UserAgent, true) => 3,
    }
}

/// The elements whose computed style differs between two style maps of
/// the same document (a full restyle against the styles before it: their
/// pseudo-elements' styles count), and those styled in only one of them:
/// what incremental layout builds again after a full restyle.
pub fn changed_styles(old: &StyleMap, new: &StyleMap) -> Vec<NodeId> {
    // Both maps hold every custom property map compared here.
    crate::computed::with_custom_memo(|| {
        let mut out: Vec<NodeId> = new
            .iter()
            .filter(|(id, s)| old.get(*id).is_none_or(|o| !Arc::ptr_eq(o, s) && **o != ***s))
            .map(|(id, _)| id)
            .collect();
        out.extend(old.iter().filter(|(id, _)| !new.contains_key(*id)).map(|(id, _)| id));
        out
    })
}

/// Compute styles for every element in `doc`, with no element hovered,
/// active or focused.
pub fn compute_styles(doc: &Document, stylist: &Stylist, viewport: &Viewport) -> StyleMap {
    compute_styles_with(doc, stylist, viewport, &NO_STATES)
}

/// Compute styles for every element in `doc` under the given interaction
/// state.
pub fn compute_styles_with(
    doc: &Document,
    stylist: &Stylist,
    viewport: &Viewport,
    states: &ElementStates,
) -> StyleMap {
    let mut styles: StyleMap = SecondaryMap::new();
    let Some(root) = doc.document_element() else {
        return styles;
    };
    let mut restyler = Restyler::new(doc, stylist, viewport, states, &[]);
    restyler.restyle_all(root, &mut styles);
    styles
}

/// What an incremental restyle did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Restyled {
    /// A layout-affecting value changed (`ComputedStyle::layout_differs`),
    /// so layout has to run again.
    pub moved: bool,
    /// Some computed value changed, so the page has to be painted again
    /// (with `moved` false: from the current layout, with the new styles).
    pub repaint: bool,
    /// Elements whose style was recomputed.
    pub styled: usize,
    /// The elements whose computed style changed (in any value), in the
    /// order they were restyled: what incremental layout rebuilds.
    pub changed: Vec<NodeId>,
}

/// One interaction state changed on the `changed` elements, under `deps`.
#[derive(Debug, Clone, Copy)]
pub struct StateChange<'a> {
    pub changed: &'a [NodeId],
    pub state: StateKind,
    pub deps: &'a InteractionDeps,
}

/// Recompute, in place, the styles a state change can affect: the changed
/// elements; for each rule of that state whose trigger matches a changed
/// element, the elements its scope names; and every descendant of an
/// element whose computed style did change, since it may inherit from
/// it. Everything else keeps its style.
pub fn restyle(
    doc: &Document,
    stylist: &Stylist,
    viewport: &Viewport,
    states: &ElementStates,
    styles: &mut StyleMap,
    change: StateChange<'_>,
) -> Restyled {
    let StateChange { changed, state, deps } = change;
    if changed.is_empty() || deps.reach(state) == Reach::None {
        return Restyled::default();
    }
    let scopes = changed.iter().map(|&e| {
        let found: Vec<&Scope> = match doc.element(e) {
            Some(element) => deps.rules_for(state).filter(|r| r.trigger.matches(element)).map(|r| &r.scope).collect(),
            None => Vec::new(),
        };
        (e, found)
    });
    let jobs = plan_jobs(doc, scopes.collect(), changed);
    run_jobs(doc, stylist, viewport, states, styles, changed, &jobs)
}

/// One element's DOM change: the classes, id and attributes that changed
/// on it (added, removed or given another value).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureChange {
    pub element: NodeId,
    pub features: Vec<Feature>,
}

/// A change to `parent`'s children: some removed, the `inserted` roots
/// placed (new or moved), or a child's text changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeChange {
    pub parent: NodeId,
    pub inserted: Vec<NodeId>,
}

/// Recompute, in place, the styles DOM changes to classes, ids and
/// attributes can affect (Blink's and Gecko's invalidation sets, in their
/// simplest form): each changed element; for each rule of a changed
/// feature whose trigger matches the element, the elements its scope
/// names; and the descendants of any element whose computed style did
/// change. A `style` attribute change is a change of the element itself.
/// Tree changes restyle the inserted subtrees whole; in the parent's
/// subtree the subjects of sibling and position selectors; around the
/// parent the subjects of `:empty`; and the `:has()` elements above.
#[allow(clippy::too_many_arguments)]
pub fn restyle_mutations(
    doc: &Document,
    stylist: &Stylist,
    viewport: &Viewport,
    states: &ElementStates,
    styles: &mut StyleMap,
    deps: &InteractionDeps,
    changes: &[FeatureChange],
    trees: &[TreeChange],
) -> Restyled {
    let mut changed: Vec<NodeId> = changes.iter().map(|c| c.element).filter(|&e| doc.element(e).is_some()).collect();
    let connected = |n: NodeId| doc.contains(n) && doc.is_connected(n);
    // Walks the tree changes call for, by root.
    let mut walks: HashMap<NodeId, SubjectKeys> = HashMap::new();
    let mut has_scopes: Vec<(NodeId, Vec<&Scope>)> = Vec::new();
    for t in trees.iter().filter(|t| connected(t.parent)) {
        for &n in &t.inserted {
            if doc.element(n).is_some() && connected(n) {
                walks.entry(n).or_default().extend(&SubjectKeys::all());
                changed.push(n);
            }
        }
        if !deps.structural.is_empty() {
            walks.entry(t.parent).or_default().extend(&deps.structural);
        }
        if !deps.empty.is_empty() {
            let around = doc.parent(t.parent).filter(|&g| doc.get(g).is_element()).unwrap_or(t.parent);
            walks.entry(around).or_default().extend(&deps.empty);
        }
        if !deps.has.is_empty() && doc.get(t.parent).is_element() {
            has_scopes.push((t.parent, deps.has.iter().collect()));
        }
    }
    if changed.is_empty() && walks.is_empty() && has_scopes.is_empty() {
        return Restyled::default();
    }
    let scopes = changes.iter().filter_map(|c| {
        let element = doc.element(c.element)?;
        // A key naming a changed feature counts as matching: the element
        // may have just lost that class or id.
        let changed_key = |key: &SubjectKey| match key {
            SubjectKey::Class(n) => c.features.iter().any(|f| matches!(f, Feature::Class(x) if x == n)),
            SubjectKey::Id(n) => c.features.iter().any(|f| matches!(f, Feature::Id(x) if x == n)),
            _ => false,
        };
        let found: Vec<&Scope> = c
            .features
            .iter()
            .filter_map(|f| deps.mutation.get(f))
            .flatten()
            .filter(|r| r.trigger.matches(element) || changed_key(&r.trigger))
            .map(|r| &r.scope)
            .collect();
        Some((c.element, found))
    });
    let mut scopes: Vec<(NodeId, Vec<&Scope>)> = scopes.collect();
    scopes.extend(has_scopes);
    changed.sort();
    changed.dedup();
    let planned = plan_jobs(doc, scopes, &changed);
    // The tree changes' walks join the planned ones, one walk per root.
    let mut singles = Vec::new();
    for (root, keys) in planned {
        match keys {
            Some(k) => walks.entry(root).or_default().extend(&k),
            None => singles.push(root),
        }
    }
    let mut jobs: Vec<(NodeId, Option<SubjectKeys>)> = walks.into_iter().map(|(n, k)| (n, Some(k))).collect();
    jobs.extend(singles.into_iter().map(|n| (n, None)));
    jobs.sort_by_key(|(n, _)| depth(doc, *n));
    run_jobs(doc, stylist, viewport, states, styles, &changed, &jobs)
}

/// The restyle jobs for changed elements and, per element, the scopes of
/// the rules it triggers: subtree walks keyed by root (with the keys of
/// the elements to recompute below it) and elements recomputed on their
/// own, parents before children.
fn plan_jobs(doc: &Document, scopes: Vec<(NodeId, Vec<&Scope>)>, changed: &[NodeId]) -> Vec<(NodeId, Option<SubjectKeys>)> {
    // Subtree walks, keyed by root, with the keys of the elements to
    // recompute below it; and elements to recompute on their own.
    let mut walks: HashMap<NodeId, SubjectKeys> = HashMap::new();
    let mut singles: Vec<NodeId> = Vec::new();
    let parent_of = |n: NodeId| doc.parent(n).filter(|&p| doc.get(p).is_element()).unwrap_or(n);
    for (e, found) in scopes {
        // Where the element of a `:has()` with `e` inside can be: an
        // ancestor of `e`, or an earlier sibling of `e` or of an ancestor.
        let mut above: Option<Vec<NodeId>> = None;
        for scope in found {
            match scope {
                Scope::Subtree(key) => walks.entry(e).or_default().insert(key.clone()),
                Scope::Siblings(key) => walks.entry(parent_of(e)).or_default().insert(key.clone()),
                Scope::Above(has) | Scope::AboveSubtree { has, .. } => {
                    let candidates = above.get_or_insert_with(|| ancestors_and_earlier_siblings(doc, e));
                    for &c in candidates.iter() {
                        if !doc.element(c).is_some_and(|el| has.matches(el)) {
                            continue;
                        }
                        match scope {
                            Scope::Above(_) => singles.push(c),
                            Scope::AboveSubtree { subject, .. } => {
                                walks.entry(c).or_default().insert(subject.clone());
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    // A changed element inside a walk is recomputed there (it is in
    // `must`); the rest are recomputed on their own.
    for &e in changed {
        if !walks.keys().any(|&r| r == e || is_inside(doc, e, r)) {
            singles.push(e);
        }
    }

    // Parents before children, so inherited values are current when a
    // child is recomputed.
    let mut jobs: Vec<(NodeId, Option<SubjectKeys>)> = walks.into_iter().map(|(n, k)| (n, Some(k))).collect();
    singles.sort();
    singles.dedup();
    jobs.extend(singles.into_iter().map(|n| (n, None)));
    jobs.sort_by_key(|(n, _)| depth(doc, *n));
    jobs
}

/// Run restyle jobs; the `changed` elements are always recomputed.
fn run_jobs(
    doc: &Document,
    stylist: &Stylist,
    viewport: &Viewport,
    states: &ElementStates,
    styles: &mut StyleMap,
    changed: &[NodeId],
    jobs: &[(NodeId, Option<SubjectKeys>)],
) -> Restyled {
    let mut must = changed.to_vec();
    must.sort();
    must.dedup();
    let mut restyler = Restyler::new(doc, stylist, viewport, states, &must);
    let mut result = Restyled::default();
    for (root, keys) in jobs {
        let (changed, moved) = restyler.restyle_subtree(*root, styles, keys.as_ref());
        result.repaint |= changed;
        result.moved |= moved;
    }
    result.styled = restyler.styled;
    result.changed = std::mem::take(&mut restyler.changed);
    result
}

fn is_inside(doc: &Document, node: NodeId, ancestor: NodeId) -> bool {
    let mut cur = doc.parent(node);
    while let Some(n) = cur {
        if n == ancestor {
            return true;
        }
        cur = doc.parent(n);
    }
    false
}

fn depth(doc: &Document, mut n: NodeId) -> usize {
    let mut d = 0;
    while let Some(p) = doc.parent(n) {
        d += 1;
        n = p;
    }
    d
}

/// `e`, its ancestors, and the earlier siblings of each of those.
fn ancestors_and_earlier_siblings(doc: &Document, e: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut cur = Some(e);
    while let Some(a) = cur {
        if doc.get(a).is_element() {
            out.push(a);
            let mut sib = doc.prev_sibling(a);
            while let Some(s) = sib {
                if doc.get(s).is_element() {
                    out.push(s);
                }
                sib = doc.prev_sibling(s);
            }
        }
        cur = doc.parent(a);
    }
    out
}

/// Computes elements' styles one at a time over a prepared rule index.
struct Restyler<'a> {
    doc: &'a Document,
    index: RuleIndex<'a>,
    /// The `::marker`, `::before` and `::after` selectors.
    pseudo_index: [RuleIndex<'a>; 3],
    caches: SelectorCaches,
    candidates: Vec<(u32, u32)>,
    quirks: QuirksMode,
    viewport: &'a Viewport,
    states: &'a ElementStates,
    initial: Arc<ComputedStyle>,
    /// Elements whose own state changed: always recomputed. Sorted.
    must: &'a [NodeId],
    styled: usize,
    /// The elements whose computed style changed.
    changed: Vec<NodeId>,
}

impl<'a> Restyler<'a> {
    fn new(
        doc: &'a Document,
        stylist: &'a Stylist,
        viewport: &'a Viewport,
        states: &'a ElementStates,
        must: &'a [NodeId],
    ) -> Self {
        let rules = stylist.active_rules(viewport);
        Self {
            doc,
            pseudo_index: [
                RuleIndex::build(rules.clone(), Some(PseudoElement::Marker)),
                RuleIndex::build(rules.clone(), Some(PseudoElement::Before)),
                RuleIndex::build(rules.clone(), Some(PseudoElement::After)),
            ],
            index: RuleIndex::build(rules, None),
            caches: SelectorCaches::default(),
            candidates: Vec::new(),
            quirks: match doc.quirks_mode {
                browser_dom::QuirksMode::Quirks => QuirksMode::Quirks,
                browser_dom::QuirksMode::LimitedQuirks => QuirksMode::LimitedQuirks,
                browser_dom::QuirksMode::NoQuirks => QuirksMode::NoQuirks,
            },
            viewport,
            states,
            initial: Arc::new(ComputedStyle::initial()),
            must,
            styled: 0,
            changed: Vec::new(),
        }
    }

    /// Style everything under `root`, in pre-order so parents are computed
    /// before children.
    fn restyle_all(&mut self, root: NodeId, styles: &mut StyleMap) -> bool {
        self.walk(root, styles, true, None).0
    }

    /// Style `root`; below it, recompute the elements whose key is in
    /// `keys` (none if `keys` is `None`), the elements whose own state
    /// changed, and every descendant of an element whose style changed
    /// (it may inherit from it). Returns whether any style changed, and
    /// whether a layout-affecting value did.
    fn restyle_subtree(&mut self, root: NodeId, styles: &mut StyleMap, keys: Option<&SubjectKeys>) -> (bool, bool) {
        match keys {
            Some(keys) => {
                let keep = |e: &browser_dom::Element| keys.matches(e);
                self.walk(root, styles, true, Some(&keep))
            }
            None => self.walk(root, styles, false, Some(&|_: &browser_dom::Element| false)),
        }
    }

    fn walk(
        &mut self,
        root: NodeId,
        styles: &mut StyleMap,
        descendants: bool,
        filter: Option<&dyn Fn(&browser_dom::Element) -> bool>,
    ) -> (bool, bool) {
        let doc = self.doc;
        let doc_root = doc.document_element();
        let mut changed = false;
        let mut moved = false;
        // (element, parent's style changed)
        let mut stack = vec![(root, true)];
        while let Some((id, forced)) = stack.pop() {
            let Some(element) = doc.element(id) else { continue };
            let recompute = forced
                || self.must.binary_search(&id).is_ok()
                || filter.is_none_or(|keep| keep(element));
            let mut changed_here = false;
            if recompute {
                let is_root = Some(id) == doc_root;
                let parent_style = doc
                    .parent(id)
                    .and_then(|p| styles.get(p))
                    .cloned()
                    .unwrap_or_else(|| self.initial.clone());
                let root_font_size = if is_root {
                    None
                } else {
                    doc_root.and_then(|r| styles.get(r)).map(|s| s.font_size)
                };
                let computed = self.style_element(id, element, &parent_style, root_font_size, is_root);
                self.styled += 1;
                let old = styles.get(id);
                if old.is_none_or(|old| **old != computed) {
                    moved |= old.is_none_or(|old| old.layout_differs(&computed));
                    styles.insert(id, Arc::new(computed));
                    changed = true;
                    changed_here = true;
                    self.changed.push(id);
                }
            }
            if descendants || changed_here {
                // `display: none` subtrees still get styles (cheap, and
                // needed if a later change shows them).
                let kids: Vec<NodeId> = doc.children(id).filter(|&c| doc.get(c).is_element()).collect();
                for c in kids.into_iter().rev() {
                    stack.push((c, changed_here));
                }
            }
        }
        (changed, moved)
    }

    /// The declarations of the rules matching the element (`pseudo`
    /// `None`) or one of its pseudo-elements (an index into
    /// `pseudo_index`), with their (level, specificity, order) sort keys.
    fn match_rules(&mut self, id: NodeId, element: &browser_dom::Element, pseudo: Option<usize>) -> Vec<(u8, u32, u32, &'a Declaration)> {
        let mut matched = Vec::new();
        let el = ElementRef::with_states(self.doc, id, self.states);
        let index = match pseudo {
            Some(i) => &self.pseudo_index[i],
            None => &self.index,
        };
        index.candidates(element, &mut self.candidates);
        if self.candidates.is_empty() {
            return matched;
        }
        let mode = if pseudo.is_some() { MatchingMode::ForStatelessPseudoElement } else { MatchingMode::Normal };
        let mut ctx = MatchingContext::new(mode, None, &mut self.caches, self.quirks, NeedsSelectorFlags::No, MatchingForInvalidation::No);
        for &(ri, si) in &self.candidates {
            let (origin, rule) = index.rules[ri as usize];
            let selector = &rule.selectors.slice()[si as usize];
            if matches_selector(selector, 0, None, &el, &mut ctx) {
                let specificity = selector.specificity();
                for d in &rule.declarations {
                    matched.push((level(origin, d.important), specificity, ri + 1, d));
                }
            }
        }
        matched
    }

    /// Match, cascade and compute one element, with its pseudo-elements.
    fn style_element(
        &mut self,
        id: NodeId,
        element: &browser_dom::Element,
        parent_style: &ComputedStyle,
        root_font_size: Option<f32>,
        is_root: bool,
    ) -> ComputedStyle {
        let doc = self.doc;
        // (level, specificity, order) sort key, then the declaration.
        let mut matched: Vec<(u8, u32, u32, &Declaration)> = self.match_rules(id, element, None);

        // Style attribute: author origin, beats any selector specificity.
        // Its `url()`s are relative to the base URL it was parsed with.
        let inline_decls: Vec<Declaration> = element
            .attr("style")
            .map(|css| {
                let mut decls = parse_declaration_block(css);
                if let Some(base) = doc.style_base(id) {
                    crate::stylesheet::resolve_declaration_urls(&mut decls, base);
                }
                decls
            })
            .unwrap_or_default();
        // Presentational hints from HTML attributes (width/height/align/bgcolor).
        let hints = presentational_hints(doc, id, element);
        let inline_order = self.index.rules.len() as u32 + 1;
        for d in &hints {
            matched.push((level(Origin::Author, false), 0, 0, d));
        }
        for d in &inline_decls {
            matched.push((level(Origin::Author, d.important), u32::MAX, inline_order, d));
        }

        matched.sort_by_key(|(l, s, o, _)| (*l, *s, *o));
        let mut style = self.cascade(&matched, parent_style, root_font_size, is_root);
        style.content.resolve_attrs(&|n| element.attr(n).map(str::to_owned));
        style.pseudo = self.style_pseudos(id, element, &style, root_font_size);
        style
    }

    /// The element's `::marker` (a list item's), `::before` and `::after`
    /// styles, each cascaded from its own rules with the element's style
    /// as the parent. A `::before`/`::after` no rule gives `content` is not
    /// computed at all (its `content` is `none`, it makes no box).
    fn style_pseudos(
        &mut self,
        id: NodeId,
        element: &browser_dom::Element,
        style: &ComputedStyle,
        root_font_size: Option<f32>,
    ) -> Option<Arc<PseudoStyles>> {
        if style.display.is_none() {
            return None;
        }
        let mut out = PseudoStyles::default();
        if style.display == crate::properties::Display::ListItem {
            let mut matched = self.match_rules(id, element, Some(0));
            matched.sort_by_key(|(l, s, o, _)| (*l, *s, *o));
            let computed = self.cascade(&matched, style, root_font_size, false);
            let mut marker = marker_style(style, &computed);
            marker.content.resolve_attrs(&|n| element.attr(n).map(str::to_owned));
            out.marker = Some(Arc::new(marker));
        }
        if generates_pseudo_elements(element) {
            for (slot, which) in [(1, false), (2, true)] {
                let mut matched = self.match_rules(id, element, Some(slot));
                let sets_content = matched.iter().any(|(_, _, _, d)| match &d.value {
                    DeclaredValue::Pending { name, .. } => name.eq_ignore_ascii_case("content"),
                    v => v.id() == Some(crate::properties::PropertyId::Content),
                });
                if !sets_content {
                    continue;
                }
                matched.sort_by_key(|(l, s, o, _)| (*l, *s, *o));
                let mut computed = self.cascade(&matched, style, root_font_size, false);
                // `normal` computes to `none` on `::before`/`::after`.
                if matches!(computed.content, ComputedContent::Normal | ComputedContent::None) || computed.display.is_none() {
                    continue;
                }
                computed.content.resolve_attrs(&|n| element.attr(n).map(str::to_owned));
                let computed = Some(Arc::new(computed));
                if which {
                    out.after = computed;
                } else {
                    out.before = computed;
                }
            }
        }
        (out != PseudoStyles::default()).then(|| Arc::new(out))
    }

    /// Cascade sorted declarations and compute the style.
    fn cascade(
        &self,
        matched: &[(u8, u32, u32, &Declaration)],
        parent_style: &ComputedStyle,
        root_font_size: Option<f32>,
        is_root: bool,
    ) -> ComputedStyle {
        let viewport = self.viewport;
        // Custom properties first, since `var()` values depend on them;
        // then declarations that reference them are substituted and parsed.
        let mut custom_decls: Vec<(&Arc<str>, &CustomValue)> = Vec::new();
        let mut has_pending = false;
        for (_, _, _, d) in matched {
            match &d.value {
                DeclaredValue::Custom { name, value } => custom_decls.push((name, value)),
                DeclaredValue::Pending { .. } => has_pending = true,
                _ => {}
            }
        }
        let custom = resolve_customs(&parent_style.custom.0, &custom_decls);
        let expanded: Vec<Vec<DeclaredValue>> = if has_pending {
            matched
                .iter()
                .filter_map(|(_, _, _, d)| match &d.value {
                    DeclaredValue::Pending { name, raw, referrer } => {
                        let mut values = expand_pending(name, raw, &custom);
                        crate::stylesheet::stamp_referrer(&mut values, referrer.as_ref());
                        Some(values)
                    }
                    _ => None,
                })
                .collect()
        } else {
            Vec::new()
        };

        // The values a declaration stands for: its own, or the expansion
        // of its `var()`s; nothing for a custom property.
        fn values_of<'v>(d: &'v Declaration, expanded: &mut std::slice::Iter<'v, Vec<DeclaredValue>>) -> &'v [DeclaredValue] {
            match &d.value {
                DeclaredValue::Pending { .. } => expanded.next().map_or(&[], Vec::as_slice),
                DeclaredValue::Custom { .. } => &[],
                v => std::slice::from_ref(v),
            }
        }
        let is_ua = |level: u8| matches!(level, 0 | 3);

        // The user-agent origin's cascaded values first: `revert` in an
        // author declaration rolls back to them. A `revert` in the
        // user-agent sheet has nothing below it: `unset`.
        let mut ua = DeclaredValues::new();
        let mut expanded_iter = expanded.iter();
        for (level, _, _, d) in matched {
            let values = values_of(d, &mut expanded_iter);
            if !is_ua(*level) {
                continue;
            }
            for v in values {
                match v {
                    DeclaredValue::Revert(id) | DeclaredValue::RevertLayer(id) => ua.clear(*id),
                    v => ua.set(v),
                }
            }
        }

        let mut decls = DeclaredValues::new();
        decls.custom = custom;
        let mut expanded_iter = expanded.iter();
        for (level, _, _, d) in matched {
            for v in values_of(d, &mut expanded_iter) {
                match v {
                    DeclaredValue::Revert(id) | DeclaredValue::RevertLayer(id) => {
                        if is_ua(*level) {
                            decls.clear(*id);
                        } else {
                            decls.copy_from(&ua, *id);
                        }
                    }
                    v => decls.set(v),
                }
            }
        }

        compute(&decls, parent_style, root_font_size, viewport, is_root)
    }
}

/// A list item's `::marker` style: inherited from the item, with the
/// properties that apply to a marker (CSS Pseudo 4 §3.6.1: the font
/// properties, `white-space`, `color`, `unicode-bidi`, `direction`,
/// `content`; and `text-transform`, which the CSS Lists 3 sheet sets on
/// it) taken from its cascaded style.
fn marker_style(item: &ComputedStyle, cascaded: &ComputedStyle) -> ComputedStyle {
    let mut m = ComputedStyle::anonymous_from(item);
    m.font_family = cascaded.font_family.clone();
    m.font_size = cascaded.font_size;
    m.font_weight = cascaded.font_weight;
    m.font_style = cascaded.font_style;
    m.font_variant = cascaded.font_variant;
    m.font_stretch = cascaded.font_stretch;
    m.font_optical_sizing = cascaded.font_optical_sizing;
    m.font_variation_settings = cascaded.font_variation_settings.clone();
    m.white_space = cascaded.white_space;
    m.color = cascaded.color;
    m.unicode_bidi = cascaded.unicode_bidi;
    m.direction = cascaded.direction;
    m.text_transform = cascaded.text_transform;
    m.content = cascaded.content.clone();
    m
}

/// Whether an element can have `::before` and `::after` boxes: not the
/// replaced elements and form widgets, whose content the engine draws
/// (`img`, `input` other than checkboxes and radios, `select`,
/// `textarea`, media, frames, `br`), nor SVG or MathML elements.
pub fn generates_pseudo_elements(e: &browser_dom::Element) -> bool {
    if e.name.ns != html5ever::ns!(html) {
        return false;
    }
    match &*e.name.local {
        "img" | "br" | "wbr" | "select" | "textarea" | "iframe" | "frame" | "video" | "audio" | "canvas" | "embed"
        | "object" | "meter" | "progress" => false,
        "input" => e
            .attr("type")
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("checkbox") || t.trim().eq_ignore_ascii_case("radio")),
        _ => true,
    }
}

/// Create and remove the document's `::before`/`::after` nodes to match
/// the styles: one per element whose style has that pseudo-element with
/// a box. Returns whether any was created or removed.
pub fn sync_pseudo_elements(doc: &mut Document, styles: &StyleMap) -> bool {
    use browser_dom::PseudoKind;
    let mut changes: Vec<(NodeId, PseudoKind, bool)> = Vec::new();
    for (id, style) in styles.iter() {
        if !doc.contains(id) {
            continue;
        }
        let Some(element) = doc.element(id) else { continue };
        let shown = !style.display.is_none() && generates_pseudo_elements(element);
        for (kind, after) in [(PseudoKind::Before, false), (PseudoKind::After, true)] {
            let want = shown && style.pseudo_style(after).is_some();
            if want != doc.pseudo_element(id, kind).is_some() {
                changes.push((id, kind, want));
            }
        }
    }
    for &(id, kind, want) in &changes {
        doc.set_pseudo_element(id, kind, want);
    }
    !changes.is_empty()
}

/// Which pseudo-element `pseudo_element_style` computes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneratedPseudo {
    Marker,
    Before,
    After,
}

/// The computed style of element `id`'s pseudo-element as
/// `getComputedStyle` gives it: cascaded from its rules with the
/// element's style (from `styles`) as the parent, whether or not it has
/// a box (`content: none` then). `None` when the element has no style.
pub fn pseudo_element_style(
    doc: &Document,
    stylist: &Stylist,
    viewport: &Viewport,
    states: &ElementStates,
    styles: &StyleMap,
    id: NodeId,
    which: GeneratedPseudo,
) -> Option<ComputedStyle> {
    let element = doc.element(id)?;
    let style = styles.get(id)?.clone();
    let root_font_size = doc.document_element().filter(|&r| r != id).and_then(|r| styles.get(r)).map(|s| s.font_size);
    let mut restyler = Restyler::new(doc, stylist, viewport, states, &[]);
    let slot = match which {
        GeneratedPseudo::Marker => 0,
        GeneratedPseudo::Before => 1,
        GeneratedPseudo::After => 2,
    };
    let mut matched = restyler.match_rules(id, element, Some(slot));
    matched.sort_by_key(|(l, s, o, _)| (*l, *s, *o));
    let computed = restyler.cascade(&matched, &style, root_font_size, false);
    let mut out = match which {
        GeneratedPseudo::Marker => marker_style(&style, &computed),
        _ => {
            let mut c = computed;
            if c.content == ComputedContent::Normal {
                c.content = ComputedContent::None;
            }
            c
        }
    };
    out.content.resolve_attrs(&|n| element.attr(n).map(str::to_owned));
    Some(out)
}

impl Stylist {
    /// How far each interaction state reaches through the selectors of all
    /// sheets, media queries included (being wrong about an inactive query
    /// only costs a wider restyle).
    pub fn interaction_deps(&self) -> InteractionDeps {
        fn walk(rules: &[Rule], deps: &mut InteractionDeps) {
            for r in rules {
                match r {
                    Rule::Style(s) => {
                        for selector in s.selectors.slice() {
                            let subject: Vec<&Component<BrowserSelectors>> = selector
                                .iter_raw_match_order()
                                .take_while(|c| !is_tree_combinator(c))
                                .collect();
                            let ctx = ScanCtx {
                                subject: compound_key(&subject),
                                has: None,
                            };
                            scan_selector(selector.iter_raw_match_order(), Reach::Element, deps, &ctx, None);
                        }
                    }
                    other => {
                        if let Some(inner) = other.applied_children() {
                            walk(inner, deps);
                        }
                    }
                }
            }
        }
        let mut deps = InteractionDeps::default();
        for sheet in &self.sheets {
            walk(&sheet.rules, &mut deps);
        }
        deps
    }
}

/// Whether a combinator separates two elements' compounds (pseudo-element
/// and shadow combinators stay within one element's compound).
fn is_tree_combinator(c: &Component<BrowserSelectors>) -> bool {
    matches!(
        c,
        Component::Combinator(
            Combinator::Child | Combinator::Descendant | Combinator::NextSibling | Combinator::LaterSibling
        )
    )
}

/// What a nested scan needs to know about the selector it is part of.
struct ScanCtx {
    /// Key of the whole selector's subject.
    subject: SubjectKey,
    /// Inside a `:has()`: the key of the element carrying it, and whether
    /// that element is the subject (the `:has()` is in the subject
    /// compound) rather than left of a combinator.
    has: Option<(SubjectKey, bool)>,
}

/// Scan a selector's components in match order (right to left). `reach` is
/// what a pseudo-class in the rightmost compound would need; each
/// combinator crossed widens it for the compounds to its left. Records
/// each state's reach and, for every state pseudo-class that can change
/// another element's matching, a `StateRule`. `outer` is the key of the
/// compound a nested selector list (`:is()`, `:not()`) sits in: an inner
/// selector's own subject compound matches that same element.
fn scan_selector<'a>(
    components: impl Iterator<Item = &'a Component<BrowserSelectors>>,
    mut reach: Reach,
    deps: &mut InteractionDeps,
    ctx: &ScanCtx,
    outer: Option<&SubjectKey>,
) {
    let components: Vec<&Component<BrowserSelectors>> = components.collect();
    for (i, compound) in components.split_inclusive(|c| is_tree_combinator(c)).enumerate() {
        let (compound, combinator) = match compound.split_last() {
            Some((last, rest)) if is_tree_combinator(last) => (rest, Some(*last)),
            _ => (compound, None),
        };
        let key = compound_key(compound);
        // A keyless subject compound of a nested selector is the element
        // of the compound around it.
        let trigger = match (&key, outer) {
            (SubjectKey::Universal, Some(o)) if i == 0 => o.clone(),
            _ => key.clone(),
        };
        for c in compound {
            match c {
                Component::NonTSPseudoClass(pc) => {
                    let state = match pc {
                        PseudoClass::Hover => Some(StateKind::Hover),
                        PseudoClass::Active => Some(StateKind::Active),
                        PseudoClass::Focus | PseudoClass::FocusVisible | PseudoClass::FocusWithin => {
                            Some(StateKind::Focus)
                        }
                        PseudoClass::Target => Some(StateKind::Target),
                        _ => None,
                    };
                    // Pseudo-classes that follow attributes: a change of
                    // the attribute is a change of what they match. For
                    // `disabled` (a fieldset's reaches its controls),
                    // `lang` and `dir` (inherited) the attribute may be on
                    // an ancestor of the matching element, so its subtree
                    // is in scope whatever the trigger.
                    let (attrs, from_ancestor): (&[&str], bool) = match pc {
                        PseudoClass::Link | PseudoClass::AnyLink | PseudoClass::Visited => (&["href"], false),
                        PseudoClass::Checked => (&["checked", "selected"], false),
                        PseudoClass::Defined => (&[crate::selector_impl::DEFINED_FEATURE], false),
                        PseudoClass::Disabled | PseudoClass::Enabled => (&["disabled"], true),
                        PseudoClass::Lang(_) => (&["lang"], true),
                        PseudoClass::Dir(_) => (&["dir"], true),
                        _ => (&[], false),
                    };
                    for attr in attrs {
                        let rules = deps.mutation.entry(Feature::Attr((*attr).to_owned())).or_default();
                        let mut add = |rule: MutationRule| {
                            if !rules.contains(&rule) {
                                rules.push(rule);
                            }
                        };
                        if from_ancestor {
                            add(MutationRule {
                                trigger: SubjectKey::Universal,
                                scope: Scope::Subtree(ctx.subject.clone()),
                            });
                        }
                        if let Some(scope) = other_scope(ctx, reach) {
                            add(MutationRule {
                                trigger: if from_ancestor { SubjectKey::Universal } else { trigger.clone() },
                                scope,
                            });
                        }
                    }
                    let Some(state) = state else { continue };
                    let r = deps.reach_mut(state);
                    *r = (*r).max(reach);
                    let Some(scope) = other_scope(ctx, reach) else { continue };
                    deps.rules.push(StateRule {
                        state,
                        trigger: trigger.clone(),
                        scope,
                    });
                }
                // Classes, ids and attributes a DOM change can alter.
                Component::Class(_)
                | Component::ID(_)
                | Component::AttributeInNoNamespaceExists { .. }
                | Component::AttributeInNoNamespace { .. }
                | Component::AttributeOther(_) => {
                    let feature = match c {
                        Component::Class(n) => Feature::Class(n.0.to_string()),
                        Component::ID(n) => Feature::Id(n.0.to_string()),
                        Component::AttributeInNoNamespaceExists { local_name_lower, .. } => {
                            Feature::Attr(local_name_lower.0.to_string())
                        }
                        Component::AttributeInNoNamespace { local_name, .. } => Feature::Attr(local_name.0.to_string()),
                        Component::AttributeOther(a) => Feature::Attr(a.local_name_lower.0.to_string()),
                        _ => continue,
                    };
                    let Some(scope) = other_scope(ctx, reach) else { continue };
                    let rules = deps.mutation.entry(feature).or_default();
                    let rule = MutationRule {
                        trigger: trigger.clone(),
                        scope,
                    };
                    if !rules.contains(&rule) {
                        rules.push(rule);
                    }
                }
                Component::Is(list) | Component::Where(list) | Component::Negation(list) => {
                    for s in list.slice() {
                        scan_selector(s.iter_raw_match_order(), reach, deps, ctx, Some(&trigger));
                    }
                }
                // An element's place among its siblings: inserting or
                // removing a sibling changes it.
                Component::Nth(_) => deps.structural.insert(ctx.subject.clone()),
                // `:nth-child(… of S)` also counts siblings matching `S`: a
                // feature `S` tests changing on a sibling counts too.
                Component::NthOf(data) => {
                    deps.structural.insert(ctx.subject.clone());
                    for s in data.selectors() {
                        scan_selector(s.iter_raw_match_order(), reach.max(Reach::Parent), deps, ctx, Some(&trigger));
                    }
                }
                Component::Empty => deps.empty.insert(ctx.subject.clone()),
                // `:has()` looks down and sideways from its element, so a
                // state inside it is on an element below or after that
                // one. The outermost `:has()` is the one whose element
                // matters; nested ones keep its context.
                Component::Has(list) => {
                    let in_subject = reach <= Reach::Element;
                    let inner_ctx = match &ctx.has {
                        Some(_) => None,
                        None => {
                            // A tree change below the `:has()` element can
                            // change what it matches.
                            let scope = if in_subject {
                                Scope::Above(trigger.clone())
                            } else {
                                Scope::AboveSubtree {
                                    has: trigger.clone(),
                                    subject: ctx.subject.clone(),
                                }
                            };
                            if !deps.has.contains(&scope) {
                                deps.has.push(scope);
                            }
                            Some(ScanCtx {
                                subject: ctx.subject.clone(),
                                has: Some((trigger.clone(), in_subject)),
                            })
                        }
                    };
                    let inside = if in_subject { Reach::Ancestors } else { Reach::Document };
                    for rs in list.iter() {
                        scan_selector(
                            rs.selector.iter_raw_match_order(),
                            reach.max(inside),
                            deps,
                            inner_ctx.as_ref().unwrap_or(ctx),
                            None,
                        );
                    }
                }
                _ => {}
            }
        }
        if let Some(Component::Combinator(comb)) = combinator {
            // A sibling combinator: inserting or removing a sibling changes
            // which elements are adjacent.
            if matches!(comb, Combinator::NextSibling | Combinator::LaterSibling) {
                deps.structural.insert(ctx.subject.clone());
            }
            reach = reach.max(match comb {
                Combinator::Child | Combinator::Descendant => Reach::Subtree,
                Combinator::NextSibling | Combinator::LaterSibling => Reach::Parent,
                _ => reach,
            });
        }
    }
}

/// Which other elements a change tested by a compound at `reach` can
/// affect: none when the compound is the subject's own (the changed
/// element is recomputed anyway), its descendants, its later siblings, or
/// for one inside a `:has()` the element carrying it (and that element's
/// subtree when the `:has()` is left of a combinator).
fn other_scope(ctx: &ScanCtx, reach: Reach) -> Option<Scope> {
    Some(match (&ctx.has, reach) {
        (Some((has, true)), _) => Scope::Above(has.clone()),
        (Some((has, false)), _) => Scope::AboveSubtree {
            has: has.clone(),
            subject: ctx.subject.clone(),
        },
        (None, Reach::None | Reach::Element) => return None,
        (None, Reach::Subtree) => Scope::Subtree(ctx.subject.clone()),
        (None, Reach::Parent | Reach::Ancestors | Reach::Document) => Scope::Siblings(ctx.subject.clone()),
    })
}

/// The key of one compound: id, else first class, else tag, else universal.
fn compound_key(compound: &[&Component<BrowserSelectors>]) -> SubjectKey {
    let mut id = None;
    let mut class = None;
    let mut tag = None;
    for c in compound {
        match c {
            Component::ID(i) => id = Some(i.0.to_string()),
            Component::Class(c) if class.is_none() => class = Some(c.0.to_string()),
            Component::LocalName(ln) => tag = Some(ln.lower_name.0.clone()),
            _ => {}
        }
    }
    if let Some(id) = id {
        SubjectKey::Id(id)
    } else if let Some(class) = class {
        SubjectKey::Class(class)
    } else if let Some(tag) = tag {
        SubjectKey::Tag(tag)
    } else {
        SubjectKey::Universal
    }
}


/// HTML attributes that map to CSS (a subset of the rendering section of
/// the HTML spec). These sit below author styles. `id` is the element's
/// node, for the table attributes a cell takes from its table
/// (`cellpadding`, `border`).
fn presentational_hints(doc: &Document, id: NodeId, e: &browser_dom::Element) -> Vec<Declaration> {
    use crate::properties::{
        BorderSpacingValue, BorderStyle, BorderWidth, DeclaredValue as D, DisplayValue, FloatValue, PropertyDeclaration as P,
        TextAlignValue, VerticalAlign, VerticalAlignValue, WhiteSpace,
    };
    use crate::values::{Length, LengthPercentage, LengthPercentageAuto, SizeValue};

    let mut out = Vec::new();
    let tag = &*e.name.local;
    let pixels = |v: &str| -> Option<f32> {
        let v = v.trim();
        let digits: String = v.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        digits.parse::<f32>().ok()
    };
    // The nearest table above a cell or row, for the attributes that
    // apply to its cells (HTML rendering §15.3.9).
    let table_above = || {
        doc.ancestors(id).find(|&a| doc.element(a).is_some_and(|t| t.name.ns == html5ever::ns!(html) && &*t.name.local == "table"))
    };
    let push = |out: &mut Vec<Declaration>, p: P| {
        out.push(Declaration {
            value: D::Value(p),
            important: false,
        })
    };
    let dim = |v: &str| -> Option<SizeValue> {
        let v = v.trim();
        if let Some(p) = v.strip_suffix('%') {
            p.trim().parse::<f32>().ok().map(SizeValue::Percent)
        } else {
            let digits: String = v.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
            digits.parse::<f32>().ok().map(|n| SizeValue::Length(Length::Px(n)))
        }
    };

    // SVG elements: the presentation attributes (SVG 2 §6.6), each parsed
    // as its property's value (a bare number where a length is taken);
    // on the outermost `<svg>`, `width` and `height` too.
    if e.name.ns == html5ever::ns!(svg) {
        let parse = |out: &mut Vec<Declaration>, name: &str, value: &str| {
            let mut input = cssparser::ParserInput::new(value);
            let mut parser = cssparser::Parser::new(&mut input);
            if let Ok(values) = crate::properties::parse_property(name, &mut parser) {
                out.extend(values.into_iter().map(|value| Declaration { value, important: false }));
                return true;
            }
            false
        };
        for a in &e.attrs {
            if a.name.prefix.is_some() {
                continue;
            }
            let name = &*a.name.local;
            if crate::svg::PRESENTATION_ATTRIBUTES.contains(&name) {
                let value = a.value.trim();
                if !parse(&mut out, name, value) && crate::svg::NUMBER_AS_LENGTH.contains(&name) && value.parse::<f32>().is_ok() {
                    parse(&mut out, name, &format!("{value}px"));
                }
            } else if matches!(name, "width" | "height")
                && tag == "svg"
                && doc.parent(id).and_then(|p| doc.element(p)).is_none_or(|p| p.name.ns != html5ever::ns!(svg))
            {
                let value = a.value.trim();
                if !parse(&mut out, name, value) && value.parse::<f32>().is_ok_and(|n| n >= 0.0) {
                    parse(&mut out, name, &format!("{value}px"));
                }
            }
        }
    }
    if matches!(tag, "img" | "video" | "iframe" | "canvas" | "embed" | "object" | "table" | "td" | "th" | "hr" | "input") {
        // An `<img>` takes them from its dimension attribute source: the
        // selected `<source>` of its `<picture>` when that one has them
        // (HTML §4.8.4.3.9, "Working sites first" 6m).
        let source = if tag == "img" && e.name.ns == html5ever::ns!(html) {
            doc.image_data(id).and_then(|d| d.dimension_source).and_then(|s| doc.element(s)).unwrap_or(e)
        } else {
            e
        };
        if let Some(w) = source.attr("width").and_then(dim) {
            push(&mut out, P::Width(w));
        }
        if let Some(h) = source.attr("height").and_then(dim) {
            push(&mut out, P::Height(h));
        }
    }
    if let Some(a) = e.attr("align") {
        let ta = match a.to_ascii_lowercase().as_str() {
            "left" => Some(TextAlignValue::Left),
            "right" => Some(TextAlignValue::Right),
            "center" | "middle" => Some(TextAlignValue::Center),
            "justify" => Some(TextAlignValue::Justify),
            _ => None,
        };
        if let Some(ta) = ta && matches!(tag, "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "td" | "th" | "tr" | "caption" | "table" | "center") {
            push(&mut out, P::TextAlign(ta));
        }
    }
    if let Some(c) = e.attr("bgcolor") {
        let mut input = cssparser::ParserInput::new(c);
        let mut parser = cssparser::Parser::new(&mut input);
        if let Ok(color) = crate::values::parse_color(&mut parser) {
            push(&mut out, P::BackgroundColor(color));
        }
    }
    if tag == "font" && let Some(c) = e.attr("color") {
        let mut input = cssparser::ParserInput::new(c);
        let mut parser = cssparser::Parser::new(&mut input);
        if let Ok(color) = crate::values::parse_color(&mut parser) {
            push(&mut out, P::Color(color));
        }
    }
    if e.attr("hidden").is_some() {
        push(&mut out, P::Display(DisplayValue::None));
    }
    // Lists (HTML rendering §15.3.7): an `ol`'s `start` and `reversed`
    // reset `list-item` (a reversed counter, its value one past `start`;
    // the hint is the one way to make a reversed counter, as in Chrome),
    // an `li`'s `value` sets it.
    if e.name.ns == html5ever::ns!(html) {
        use crate::content::{CounterEntry, CounterList};
        let list_item = |value: i64, written: bool, reversed: bool| {
            CounterList(Arc::from(vec![CounterEntry {
                name: Arc::from("list-item"),
                value: value.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                written,
                reversed,
            }]))
        };
        if tag == "ol" {
            let start = e.attr("start").and_then(browser_dom::parse_html_integer);
            if e.attr("reversed").is_some() {
                push(&mut out, P::CounterReset(list_item(start.map_or(0, |s| s + 1), start.is_some(), true)));
            } else if let Some(s) = start {
                push(&mut out, P::CounterReset(list_item(s - 1, true, false)));
            }
        }
        if tag == "li"
            && let Some(v) = e.attr("value").and_then(browser_dom::parse_html_integer)
        {
            push(&mut out, P::CounterSet(list_item(v, true, false)));
        }
    }
    // Tables (HTML rendering §15.3.9): `cellspacing` is the table's
    // border-spacing, `border` its 1px outset border, `align` floats or
    // centres it; a cell takes `cellpadding` as padding and a 1px inset
    // border from a table with a non-zero `border`, `valign` as
    // vertical-align, `nowrap` as white-space.
    if tag == "table" {
        if let Some(s) = e.attr("cellspacing").and_then(pixels) {
            push(&mut out, P::BorderSpacing(BorderSpacingValue(Length::Px(s), None)));
        }
        if let Some(b) = e.attr("border") {
            let width = pixels(b).unwrap_or(1.0);
            if width > 0.0 {
                for p in [
                    P::BorderTopWidth(BorderWidth::Length(Length::Px(width))),
                    P::BorderRightWidth(BorderWidth::Length(Length::Px(width))),
                    P::BorderBottomWidth(BorderWidth::Length(Length::Px(width))),
                    P::BorderLeftWidth(BorderWidth::Length(Length::Px(width))),
                    P::BorderTopStyle(BorderStyle::Outset),
                    P::BorderRightStyle(BorderStyle::Outset),
                    P::BorderBottomStyle(BorderStyle::Outset),
                    P::BorderLeftStyle(BorderStyle::Outset),
                ] {
                    push(&mut out, p);
                }
            }
        }
        match e.attr("align").map(|a| a.to_ascii_lowercase()).as_deref() {
            Some("center") => {
                push(&mut out, P::MarginLeft(LengthPercentageAuto::Auto));
                push(&mut out, P::MarginRight(LengthPercentageAuto::Auto));
            }
            Some("left") => push(&mut out, P::Float(FloatValue::Left)),
            Some("right") => push(&mut out, P::Float(FloatValue::Right)),
            _ => {}
        }
    }
    if matches!(tag, "td" | "th") {
        if let Some(table) = table_above().and_then(|t| doc.element(t)) {
            if let Some(p) = table.attr("cellpadding").and_then(pixels) {
                for side in [P::PaddingTop, P::PaddingRight, P::PaddingBottom, P::PaddingLeft] {
                    push(&mut out, side(LengthPercentage::Length(Length::Px(p))));
                }
            }
            if table.attr("border").is_some_and(|b| pixels(b).unwrap_or(1.0) > 0.0) {
                for p in [
                    P::BorderTopWidth(BorderWidth::Length(Length::Px(1.0))),
                    P::BorderRightWidth(BorderWidth::Length(Length::Px(1.0))),
                    P::BorderBottomWidth(BorderWidth::Length(Length::Px(1.0))),
                    P::BorderLeftWidth(BorderWidth::Length(Length::Px(1.0))),
                    P::BorderTopStyle(BorderStyle::Inset),
                    P::BorderRightStyle(BorderStyle::Inset),
                    P::BorderBottomStyle(BorderStyle::Inset),
                    P::BorderLeftStyle(BorderStyle::Inset),
                ] {
                    push(&mut out, p);
                }
            }
        }
        if e.attr("nowrap").is_some() {
            push(&mut out, P::WhiteSpace(WhiteSpace::Nowrap));
        }
    }
    if matches!(tag, "td" | "th" | "tr" | "thead" | "tbody" | "tfoot")
        && let Some(v) = e.attr("valign")
    {
        let va = match v.to_ascii_lowercase().as_str() {
            "top" => Some(VerticalAlignValue::Keyword(VerticalAlign::Top)),
            "middle" | "center" => Some(VerticalAlignValue::Keyword(VerticalAlign::Middle)),
            "bottom" => Some(VerticalAlignValue::Keyword(VerticalAlign::Bottom)),
            "baseline" => Some(VerticalAlignValue::Keyword(VerticalAlign::Baseline)),
            _ => None,
        };
        if let Some(va) = va {
            push(&mut out, P::VerticalAlign(va));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::properties::Display;
    use crate::ua::ua_stylesheet;
    use browser_dom::parse_html;

    fn styles_for(html: &str, css: &str) -> (Document, StyleMap) {
        let doc = parse_html(html.as_bytes());
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse(css, Origin::Author)));
        let styles = compute_styles(&doc, &stylist, &Viewport::default());
        (doc, styles)
    }

    fn find(doc: &Document, tag: &str) -> NodeId {
        doc.descendants(doc.root())
            .find(|&n| doc.element(n).is_some_and(|e| &*e.name.local == tag))
            .expect("element")
    }

    #[test]
    fn cascade_order_and_inheritance() {
        let (doc, styles) = styles_for(
            "<div id=d style='font-size: 20px'><p class=c>t <em>e</em></p></div>",
            "p { color: red; margin-top: 1em } .c { color: blue } div p { color: green } p { color: yellow !important }",
        );
        let p = find(&doc, "p");
        let s = &styles[p];
        assert_eq!(s.color.to_rgba8(), [255, 255, 0, 255]); // !important wins
        assert_eq!(s.font_size, 20.0); // inherited from div's style attr
        assert_eq!(s.margin.top, crate::values::ComputedLpAuto::Px(20.0)); // 1em of own font size
        assert_eq!(s.display, Display::Block); // UA sheet
        let em = find(&doc, "em");
        assert_eq!(styles[em].font_style, crate::properties::FontStyle::Italic);
        assert_eq!(styles[em].color.to_rgba8(), [255, 255, 0, 255]); // inherited
        assert_eq!(styles[em].display, Display::Inline);
    }

    #[test]
    fn specificity_beats_order() {
        let (doc, styles) = styles_for(
            "<p id=x class=y>t</p>",
            "#x { color: red } .y { color: blue } p { color: green }",
        );
        let p = find(&doc, "p");
        assert_eq!(styles[p].color.to_rgba8(), [255, 0, 0, 255]);
    }

    #[test]
    fn media_queries_apply_by_viewport() {
        let (doc, styles) = styles_for(
            "<p>t</p>",
            "p { color: red } @media (max-width: 500px) { p { color: blue } }",
        );
        let p = find(&doc, "p");
        assert_eq!(styles[p].color.to_rgba8(), [255, 0, 0, 255]);
    }

    #[test]
    fn root_and_absolute_blockify() {
        let (doc, styles) = styles_for(
            "<span style='position:absolute'>a</span>",
            "html { display: inline }",
        );
        let html = doc.document_element().expect("html element");
        assert_eq!(styles[html].display, Display::Block);
        let span = find(&doc, "span");
        assert_eq!(styles[span].display, Display::Block);
    }

    /// Flex and grid items blockify (CSS Display 3 §2.7); `contents`
    /// stays; an absolutely positioned box computes `float: none`.
    #[test]
    fn flex_and_grid_items_blockify() {
        let (doc, styles) = styles_for(
            "<div id=g><span>a</span><b>b</b><i>c</i></div><div id=f><em>d</em></div><u>e</u>",
            "#g { display: grid } #f { display: inline-flex } b { display: inline-grid } i { display: contents } u { position: absolute; float: left }",
        );
        assert_eq!(styles[find(&doc, "span")].display, Display::Block);
        assert_eq!(styles[find(&doc, "b")].display, Display::Grid);
        assert_eq!(styles[find(&doc, "i")].display, Display::Contents);
        assert_eq!(styles[find(&doc, "em")].display, Display::Block);
        assert_eq!(styles[find(&doc, "u")].float, crate::properties::Float::None);
        assert_eq!(styles[find(&doc, "u")].original_display, Display::Inline);
    }

    #[test]
    fn example_com_rules_apply() {
        let (doc, styles) = styles_for(
            "<!doctype html><html><head><style>body{background:#eee;width:60vw;margin:15vh auto;font-family:system-ui,sans-serif}h1{font-size:1.5em}div{opacity:0.8}a:link,a:visited{color:#348}</style></head><body><div><h1>t</h1><p><a href=\"https://iana.org/\">Learn more</a></p></div></body></html>",
            "body{background:#eee;width:60vw;margin:15vh auto;font-family:system-ui,sans-serif}h1{font-size:1.5em}div{opacity:0.8}a:link,a:visited{color:#348}",
        );
        let body = find(&doc, "body");
        assert_eq!(styles[body].background_color.to_rgba8(), [238, 238, 238, 255]);
        let a = find(&doc, "a");
        assert_eq!(styles[a].color.to_rgba8(), [0x33, 0x44, 0x88, 255]);
        let div = find(&doc, "div");
        assert_eq!(styles[div].opacity, 0.8);
    }

    #[test]
    fn revert_rolls_back_to_the_user_agent_sheet() {
        // `b` reverts to the UA sheet's bold; `p` reverts a color the UA
        // sheet does not set, which is `unset`: inherited from `div`;
        // `revert-layer` without layers is the same; `em` reverts to the
        // UA sheet's italic over an author rule.
        let (doc, styles) = styles_for(
            "<div><p style='color: revert'>t <b>x</b></p><em>e</em></div>",
            "div { color: blue } p { color: red; font-size: 30px } b { font-weight: revert; font-size: revert-layer } em { font-style: normal } em { font-style: revert }",
        );
        let p = find(&doc, "p");
        assert_eq!(styles[p].color.to_rgba8(), [0, 0, 255, 255]);
        assert_eq!(styles[p].font_size, 30.0);
        let b = find(&doc, "b");
        assert_eq!(styles[b].font_weight, 700);
        assert_eq!(styles[b].font_size, 30.0, "unset: inherited");
        assert_eq!(styles[b].color.to_rgba8(), [0, 0, 255, 255]);
        let em = find(&doc, "em");
        assert_eq!(styles[em].font_style, crate::properties::FontStyle::Italic, "the UA sheet's italic");
    }

    #[test]
    fn decorations_are_the_list_of_decorating_boxes() {
        // `em` declares no lines: it carries `u`'s entry (wavy red 2px, in
        // `u`'s 20px font) and shares the list, while its own
        // `text-decoration-*` stay initial for `getComputedStyle`. `b`
        // declares its own line: `s`'s blue line-through stays first and
        // `b`'s underline (its own currentcolor, solid) is added after it.
        // An inline-block, a float and an absolute box start afresh: `s`'s
        // line does not reach them, their own lines do.
        let (doc, styles) = styles_for(
            "<u style='text-decoration: underline wavy red 2px; font-size: 20px'><em style='font-size: 30px'>x</em></u>\
             <s style='text-decoration-color: blue'><b style='text-decoration: underline; color: green'>y</b>\
             <span style='display:inline-block'>z</span><i style='float:left'>f</i>\
             <q style='position:absolute; text-decoration: overline'>a</q></s>",
            "",
        );
        use crate::properties::TextDecorationStyle;
        let (u, em) = (find(&doc, "u"), find(&doc, "em"));
        assert_eq!(styles[em].decorations.len(), 1);
        let d = &styles[em].decorations[0];
        assert!(d.lines.underline && !d.lines.line_through);
        assert_eq!(d.style, TextDecorationStyle::Wavy);
        assert_eq!(d.color.to_rgba8(), [255, 0, 0, 255]);
        assert_eq!(d.thickness, crate::computed::DecorationThickness::Length(crate::values::ComputedLp::Px(2.0)));
        assert_eq!(d.font.size, 20.0, "the decorating box's font, not the text's");
        assert!(Arc::ptr_eq(&styles[em].decorations, &styles[u].decorations), "shared when nothing is added");
        assert!(styles[em].decoration_lines().underline);
        assert_eq!(styles[em].text_decoration_style, TextDecorationStyle::Solid, "own value for the CSSOM");
        assert_eq!(styles[em].text_decoration_color.to_rgba8(), [0, 0, 0, 255]);
        let b = find(&doc, "b");
        assert_eq!(styles[b].decorations.len(), 2);
        assert!(styles[b].decorations[0].lines.line_through);
        assert_eq!(styles[b].decorations[0].color.to_rgba8(), [0, 0, 255, 255]);
        assert!(styles[b].decorations[1].lines.underline);
        assert_eq!(styles[b].decorations[1].color.to_rgba8(), [0, 128, 0, 255], "its own currentcolor");
        assert_eq!(styles[b].decorations[1].style, TextDecorationStyle::Solid);
        assert!(styles[find(&doc, "span")].decorations.is_empty(), "inline-block");
        assert!(styles[find(&doc, "i")].decorations.is_empty(), "float");
        let q = &styles[find(&doc, "q")].decorations;
        assert_eq!(q.len(), 1, "absolute: its own line only");
        assert!(q[0].lines.overline && !q[0].lines.line_through);
    }

    #[test]
    fn direction_and_unicode_bidi_cascade_through_the_ua_rules() {
        let (doc, styles) = styles_for(
            "<div dir=rtl><p>x<span style='float:inline-start'>f</span><i style='float:inline-end'>g</i>\
             <bdo dir=ltr>y</bdo></p><pre dir=auto>\u{5e9}</pre><b dir=auto>\u{5e9}</b><u style='direction:ltr'>z</u></div>",
            "",
        );
        use crate::properties::{Direction, Float, UnicodeBidi};
        let div = &styles[find(&doc, "div")];
        assert_eq!((div.direction, div.unicode_bidi), (Direction::Rtl, UnicodeBidi::Isolate), "[dir]:dir(rtl) and [dir=rtl]");
        let p = &styles[find(&doc, "p")];
        assert_eq!((p.direction, p.unicode_bidi), (Direction::Rtl, UnicodeBidi::Isolate), "inherited direction, block isolate");
        assert_eq!(styles[find(&doc, "span")].float, Float::Right, "inline-start under rtl");
        assert_eq!(styles[find(&doc, "i")].float, Float::Left, "inline-end under rtl");
        let bdo = &styles[find(&doc, "bdo")];
        assert_eq!((bdo.direction, bdo.unicode_bidi), (Direction::Ltr, UnicodeBidi::IsolateOverride));
        let pre = &styles[find(&doc, "pre")];
        assert_eq!((pre.direction, pre.unicode_bidi), (Direction::Rtl, UnicodeBidi::Plaintext), "dir=auto from the text");
        let b = &styles[find(&doc, "b")];
        assert_eq!((b.direction, b.unicode_bidi), (Direction::Rtl, UnicodeBidi::Isolate));
        let u = &styles[find(&doc, "u")];
        assert_eq!((u.direction, u.unicode_bidi), (Direction::Ltr, UnicodeBidi::Normal), "the property itself");
        assert_eq!(crate::serialize::resolved_value(bdo, crate::properties::PropertyId::UnicodeBidi, None), "isolate-override");
        assert_eq!(crate::serialize::resolved_value(div, crate::properties::PropertyId::Direction, None), "rtl");
    }

    #[test]
    fn underline_position_offset_and_skip_ink_compute_and_inherit() {
        let (doc, styles) = styles_for(
            "<p style='font-size: 20px; text-underline-position: under left; text-underline-offset: 50%; text-decoration-skip-ink: none; text-decoration: underline'>\
             <em style='text-underline-offset: 3px'>x</em></p>",
            "",
        );
        use crate::computed::UnderlineOffset;
        let (p, em) = (find(&doc, "p"), find(&doc, "em"));
        assert_eq!(styles[p].text_underline_position.to_css(), "under left");
        assert_eq!(styles[p].text_underline_offset, UnderlineOffset::Px(10.0), "a percentage of 1em");
        assert_eq!(styles[p].text_decoration_skip_ink, crate::properties::TextDecorationSkipInk::None);
        assert_eq!(styles[em].text_underline_position.to_css(), "under left", "inherited");
        assert_eq!(styles[em].text_underline_offset, UnderlineOffset::Px(3.0));
        assert_eq!(styles[em].text_decoration_skip_ink, crate::properties::TextDecorationSkipInk::None);
        // The decorating box's offset and position go with its entry.
        let d = &styles[em].decorations[0];
        assert_eq!(d.underline_offset, UnderlineOffset::Px(10.0));
        assert!(d.underline_position.under);
    }

    #[test]
    fn overflow_pairs_its_axes_and_propagates_to_the_viewport() {
        use crate::computed::viewport_overflow;
        use crate::properties::Overflow;
        // CSS Overflow 3 §3.1: `visible` beside a scrolling axis computes
        // to `auto`, `clip` to `hidden`; `visible` beside `clip` stays.
        let (doc, styles) = styles_for(
            "<div id=a style='overflow-x: auto'></div><div id=b style='overflow: clip scroll'></div>\
             <div id=c style='overflow: visible clip'></div><div id=d style='overflow-y: hidden'></div>",
            "",
        );
        let by_id = |id: &str| {
            doc.descendants(doc.root())
                .find(|&n| doc.element(n).is_some_and(|e| e.id() == Some(id)))
                .expect("element")
        };
        let o = |id: &str| {
            let s = &styles[by_id(id)];
            (s.overflow_x, s.overflow_y)
        };
        assert_eq!(o("a"), (Overflow::Auto, Overflow::Auto));
        assert_eq!(o("b"), (Overflow::Hidden, Overflow::Scroll));
        assert_eq!(o("c"), (Overflow::Visible, Overflow::Clip));
        assert_eq!(o("d"), (Overflow::Auto, Overflow::Hidden));
        // §3.3: the viewport takes the root's `overflow`, or the body's
        // when the root's is `visible`; `visible` is `auto` and `clip`
        // is `hidden` on the viewport; an unrendered body or root does
        // not propagate.
        let viewport = |html: &str, css: &str| {
            let (doc, styles) = styles_for(html, css);
            let v = viewport_overflow(&doc, &styles);
            let name = v.source.and_then(|n| doc.element(n)).map(|e| e.name.local.to_string());
            (v.x, v.y, name)
        };
        assert_eq!(viewport("<body></body>", ""), (Overflow::Auto, Overflow::Auto, Some("body".into())));
        assert_eq!(viewport("<body style='overflow: hidden'></body>", ""), (Overflow::Hidden, Overflow::Hidden, Some("body".into())));
        assert_eq!(
            viewport("<body style='overflow: hidden'></body>", "html { overflow-y: scroll }"),
            (Overflow::Auto, Overflow::Scroll, Some("html".into()))
        );
        assert_eq!(viewport("<body style='overflow: clip'></body>", ""), (Overflow::Hidden, Overflow::Hidden, Some("body".into())));
        assert_eq!(
            viewport("<body style='overflow: hidden; display: none'></body>", ""),
            (Overflow::Auto, Overflow::Auto, Some("html".into()))
        );
        assert_eq!(viewport("<body style='overflow: hidden'></body>", "html { display: none }"), (Overflow::Auto, Overflow::Auto, None));
    }

    #[test]
    fn scroll_properties_compute_and_scrollbar_color_inherits() {
        use crate::properties::{Overflow, ScrollbarColor, Sides, SnapStrictness};
        use crate::values::{ComputedLpAuto, Rgba};
        let (doc, styles) = styles_for(
            "<div style='color: rgb(1, 2, 3); scrollbar-color: currentcolor red; font-size: 10px; scroll-margin: 1em -2px; \
             scroll-padding: 5% auto; scroll-snap-type: y mandatory'><p>t</p></div><textarea></textarea><input><select></select>",
            "",
        );
        let s = &styles[find(&doc, "div")];
        let p = &styles[find(&doc, "p")];
        assert_eq!(
            s.scrollbar_color,
            ScrollbarColor::Colors {
                thumb: Rgba::rgb8(1, 2, 3),
                track: Rgba::rgb8(255, 0, 0)
            }
        );
        assert_eq!(p.scrollbar_color, s.scrollbar_color, "inherited");
        assert_eq!(
            s.scroll_margin,
            Sides {
                top: 10.0,
                right: -2.0,
                bottom: 10.0,
                left: -2.0
            }
        );
        assert_eq!(p.scroll_margin, Sides::all(0.0), "not inherited");
        assert_eq!(s.scroll_padding.top, ComputedLpAuto::Percent(5.0));
        assert_eq!(s.scroll_padding.right, ComputedLpAuto::Auto);
        assert_eq!(s.scroll_snap_type.strictness(), Some(SnapStrictness::Mandatory));
        assert_eq!(p.scroll_snap_type.strictness(), None);
        // The UA sheet: a textarea is a scroll container, an input and a
        // select scroll only to their caret.
        assert_eq!(styles[find(&doc, "textarea")].overflow_y, Overflow::Auto);
        assert_eq!(styles[find(&doc, "input")].overflow_y, Overflow::Hidden);
        assert_eq!(styles[find(&doc, "select")].overflow_x, Overflow::Hidden);
    }

    #[test]
    fn hidden_and_head_are_display_none() {
        let (doc, styles) = styles_for("<div hidden>x</div>", "");
        assert_eq!(styles[find(&doc, "div")].display, Display::None);
        assert_eq!(styles[find(&doc, "head")].display, Display::None);
    }

    #[test]
    fn custom_properties_inherit_and_substitute() {
        let (doc, styles) = styles_for(
            "<div><p>t <em>e</em></p></div>",
            ":root { --c: red; --m: 1px 2px } p { color: var(--c); margin: var(--m) } em { background-color: rgb(var(--r, 0), 128, 0) }",
        );
        let p = find(&doc, "p");
        assert_eq!(styles[p].color.to_rgba8(), [255, 0, 0, 255]);
        assert_eq!(styles[p].margin.top, crate::values::ComputedLpAuto::Px(1.0));
        assert_eq!(styles[p].margin.right, crate::values::ComputedLpAuto::Px(2.0));
        let em = find(&doc, "em");
        // Fallback inside a function; the map itself is inherited.
        assert_eq!(styles[em].background_color.to_rgba8(), [0, 128, 0, 255]);
        assert_eq!(styles[em].custom.get("--c").map(|v| &**v), Some("red"));
        assert!(Arc::ptr_eq(&styles[em].custom.0, &styles[p].custom.0), "unchanged maps are shared");
        // A full restyle's comparison (`changed_styles`): equal maps from
        // two cascades compare equal, a changed value does not.
        let css = ":root { --c: red; --m: 1px 2px } p { color: var(--c); margin: var(--m) } em { background-color: rgb(var(--r, 0), 128, 0) }";
        let cascade = |css: &str| {
            let mut stylist = Stylist::new();
            stylist.add_sheet(ua_stylesheet());
            stylist.add_sheet(Arc::new(Stylesheet::parse(css, Origin::Author)));
            compute_styles(&doc, &stylist, &Viewport::default())
        };
        assert!(changed_styles(&styles, &cascade(css)).is_empty(), "the same styles again: nothing changed");
        let changed = changed_styles(&styles, &cascade(&format!("{css} p {{ --x: 1 }}")));
        assert!(changed.contains(&p) && changed.contains(&em), "a custom property changed: {changed:?}");
    }

    #[test]
    fn missing_reference_is_unset_not_the_previous_value() {
        // The later declaration wins the cascade, then fails at
        // computed-value time, which means `unset`: inherited color.
        let (doc, styles) = styles_for(
            "<body><p>t</p></body>",
            "body { color: blue } p { color: green; color: var(--nope) }",
        );
        let p = find(&doc, "p");
        assert_eq!(styles[p].color.to_rgba8(), [0, 0, 255, 255]);
    }

    #[test]
    fn custom_chains_overrides_and_style_attribute() {
        let (doc, styles) = styles_for(
            "<div><p style='--w: var(--base); width: var(--w)'>t<span>s</span></p></div>",
            ":root { --base: 20px; --c: red } div { --c: var(--other, blue) } p { color: var(--c) } span { color: var(--c) }",
        );
        let p = find(&doc, "p");
        assert_eq!(styles[p].width, crate::values::ComputedSize::Px(20.0));
        assert_eq!(styles[p].color.to_rgba8(), [0, 0, 255, 255]);
        let span = find(&doc, "span");
        assert_eq!(styles[span].color.to_rgba8(), [0, 0, 255, 255]);
    }

    /// Relative `url()`s are made absolute: a style attribute's against the
    /// document's base URL, a stylesheet's against the sheet's URL, in
    /// every image-taking property.
    #[test]
    fn relative_urls_resolve_in_style_attributes_and_sheets() {
        use crate::image::ComputedImage;
        let mut doc = parse_html(
            b"<div id=a style='background-image:url(bg.png);mask-image:url(m.svg);cursor:url(c.png), auto'></div><p>t</p>",
        );
        doc.base_url = Some(url::Url::parse("https://example.org/dir/page.html").expect("url"));
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        let sheet_url = url::Url::parse("https://cdn.example.org/css/site.css").expect("url");
        stylist.add_sheet(Arc::new(Stylesheet::parse_with_base(
            "p { mask-image: url(../i/m.svg); background-image: image-set(url(a.png) 1x, url(b.png) 2x); cursor: url(/c.cur), pointer }",
            Origin::Author,
            Some(&sheet_url),
        )));
        let styles = compute_styles(&doc, &stylist, &Viewport::default());
        let url = |i: &ComputedImage| match i {
            ComputedImage::Url(u) => u.to_string(),
            other => format!("{other:?}"),
        };
        let a = find(&doc, "div");
        assert_eq!(url(&styles[a].background_images[0]), "https://example.org/dir/bg.png");
        assert_eq!(url(&styles[a].mask_images[0]), "https://example.org/dir/m.svg");
        assert_eq!(&*styles[a].cursor.images[0].url, "https://example.org/dir/c.png");
        let p = find(&doc, "p");
        assert_eq!(url(&styles[p].mask_images[0]), "https://cdn.example.org/i/m.svg");
        assert_eq!(&*styles[p].cursor.images[0].url, "https://cdn.example.org/c.cur");
        match &styles[p].background_images[0] {
            ComputedImage::ImageSet(set) => {
                let urls: Vec<String> = set.iter().map(|c| url(&c.image)).collect();
                assert_eq!(urls, ["https://cdn.example.org/css/a.png", "https://cdn.example.org/css/b.png"]);
            }
            other => panic!("image-set: {other:?}"),
        }
    }

    /// DOM changes to classes, ids and attributes restyle only what their
    /// selectors can reach, and the result equals a full restyle.
    #[test]
    fn mutation_restyle_matches_full_restyle() {
        let mut doc = parse_html(
            b"<div id=d><a id=link>l</a><section><ul><li>i</li></ul></section>\
              <p class=a>1</p><p class=b>2</p><ol><li><span>s</span></li></ol><p>x</p><em>e</em></div>",
        );
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse(
            ".on { color: red } ul { display: none } .open > ul { display: block } .a + .b { color: blue } \
             li[data-x] span { font-weight: bold } #sel p { color: green } div:has(> .flag) { background-color: purple }",
            Origin::Author,
        )));
        let vp = Viewport::default();
        let states = ElementStates::default();
        let deps = stylist.interaction_deps();
        let mut styles = compute_styles(&doc, &stylist, &vp);
        let nth = |doc: &Document, tag: &str, n: usize| {
            doc.descendants(doc.root()).filter(|&i| doc.element(i).is_some_and(|e| &*e.name.local == tag)).nth(n).expect("element")
        };
        // One change: set or remove an attribute, restyle, compare.
        let mut step = |doc: &mut Document, el: NodeId, attr: &str, value: Option<&str>, features: Vec<Feature>| {
            let e = doc.get_mut(el).as_element_mut().expect("element");
            match value {
                Some(v) => e.set_attr(attr, v),
                None => e.remove_attr(attr),
            }
            let r = restyle_mutations(&doc, &stylist, &vp, &states, &mut styles, &deps, &[FeatureChange { element: el, features }], &[]);
            let full = compute_styles(doc, &stylist, &vp);
            for (id, s) in full.iter() {
                assert_eq!(**s, *styles[id], "{attr}={value:?}: element {id:?}");
            }
            r
        };
        let link = nth(&doc, "a", 0);
        let r = step(&mut doc, link, "class", Some("on"), vec![Feature::Class("on".into())]);
        assert!(r.repaint && !r.moved && r.styled <= 3, "a colour: repaint only, {r:?}");
        let section = nth(&doc, "section", 0);
        let r = step(&mut doc, section, "class", Some("open"), vec![Feature::Class("open".into())]);
        assert!(r.moved, "display: layout");
        let first = nth(&doc, "p", 0);
        step(&mut doc, first, "class", None, vec![Feature::Class("a".into())]);
        let li = nth(&doc, "li", 1);
        step(&mut doc, li, "data-x", Some(""), vec![Feature::Attr("data-x".into())]);
        let div = nth(&doc, "div", 0);
        step(&mut doc, div, "id", Some("sel"), vec![Feature::Id("d".into()), Feature::Id("sel".into()), Feature::Attr("id".into())]);
        let em = nth(&doc, "em", 0);
        let r = step(&mut doc, em, "class", Some("flag"), vec![Feature::Class("flag".into())]);
        assert!(r.repaint, ":has() reaches the parent");

        // Attribute-following pseudo-classes: `disabled` and `href` reach a
        // sibling, `lang` the descendants.
        let mut doc = parse_html(
            b"<fieldset><input><label>l</label></fieldset><p><input><label>m</label></p><div><p><b>t</b></p></div><a>x</a><i>y</i>",
        );
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse(
            "input:disabled + label { color: gray } b:lang(fr) { color: blue } a:link + i { color: red }",
            Origin::Author,
        )));
        let deps = stylist.interaction_deps();
        let mut styles = compute_styles(&doc, &stylist, &vp);
        let mut step = |doc: &mut Document, el: NodeId, attr: &str, value: &str| {
            doc.get_mut(el).as_element_mut().expect("element").set_attr(attr, value);
            let changes = [FeatureChange { element: el, features: vec![Feature::Attr(attr.to_owned())] }];
            let r = restyle_mutations(&doc, &stylist, &vp, &states, &mut styles, &deps, &changes, &[]);
            let full = compute_styles(doc, &stylist, &vp);
            for (id, s) in full.iter() {
                assert_eq!(**s, *styles[id], "{attr}: element {id:?}");
            }
            assert!(r.repaint, "{attr} restyled something");
        };
        // A fieldset's `disabled` reaches the controls inside it.
        let fieldset = nth(&doc, "fieldset", 0);
        step(&mut doc, fieldset, "disabled", "");
        let input = nth(&doc, "input", 1);
        step(&mut doc, input, "disabled", "");
        let div = nth(&doc, "div", 0);
        step(&mut doc, div, "lang", "fr");
        let a = nth(&doc, "a", 0);
        step(&mut doc, a, "href", "#");
    }

    /// Tree changes restyle the inserted subtrees, the sibling and
    /// position selectors' subjects, `:empty` and `:has()`, and the result
    /// equals a full restyle.
    #[test]
    fn tree_change_restyle_matches_full_restyle() {
        let mut doc = parse_html(
            b"<ul id=u><li>1</li><li>2</li></ul><div id=e></div><section id=h><p>p</p></section>\
              <div id=red><span id=mover>m</span></div><div id=blue></div><ol id=o><li>a</li></ol>",
        );
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse(
            "li:first-child { color: red } li + li { font-weight: bold } li:nth-child(odd) { background-color: yellow } \
             div:empty { height: 5px } div:empty + section { color: green } section:has(> .x) { color: blue } \
             #red { color: red } #blue { color: blue } ol li:last-child b { color: purple }",
            Origin::Author,
        )));
        let vp = Viewport::default();
        let states = ElementStates::default();
        let deps = stylist.interaction_deps();
        let mut styles = compute_styles(&doc, &stylist, &vp);
        let by_id = |doc: &Document, id: &str| doc.descendants(doc.root()).find(|&n| doc.element(n).is_some_and(|e| e.id() == Some(id))).expect(id);
        // One change: apply `f`, report the parent and the inserted roots.
        let mut step = |doc: &mut Document, what: &str, f: &dyn Fn(&mut Document) -> (NodeId, Vec<NodeId>)| {
            let (parent, inserted) = f(doc);
            let r = restyle_mutations(doc, &stylist, &vp, &states, &mut styles, &deps, &[], &[TreeChange { parent, inserted }]);
            let full = compute_styles(doc, &stylist, &vp);
            for (id, s) in full.iter() {
                assert_eq!(**s, *styles[id], "{what}: element {id:?}");
            }
            r
        };
        step(&mut doc, "append", &|d| {
            let u = by_id(d, "u");
            let li = d.create_html_element("li");
            d.append_child(u, li);
            (u, vec![li])
        });
        step(&mut doc, "prepend", &|d| {
            let u = by_id(d, "u");
            let li = d.create_html_element("li");
            let first = d.first_child(u);
            match first {
                Some(f) => d.insert_before(f, li),
                None => d.append_child(u, li),
            }
            (u, vec![li])
        });
        step(&mut doc, "remove", &|d| {
            let u = by_id(d, "u");
            let first = d.children(u).find(|&c| d.get(c).is_element()).expect("li");
            d.detach(first);
            (u, vec![])
        });
        step(&mut doc, "empty gains a child", &|d| {
            let e = by_id(d, "e");
            let t = d.create_text("t");
            d.append_child(e, t);
            (e, vec![t])
        });
        step(&mut doc, "empty loses it", &|d| {
            let e = by_id(d, "e");
            let t = d.first_child(e).expect("text");
            d.detach(t);
            (e, vec![])
        });
        step(&mut doc, ":has() child", &|d| {
            let h = by_id(d, "h");
            let x = d.create_html_element("i");
            d.get_mut(x).as_element_mut().expect("i").set_attr("class", "x");
            d.append_child(h, x);
            (h, vec![x])
        });
        step(&mut doc, "a subtree, inheriting", &|d| {
            let o = by_id(d, "o");
            let li = d.create_html_element("li");
            let b = d.create_html_element("b");
            d.append_child(li, b);
            d.append_child(o, li);
            (o, vec![li])
        });
        // A move is a removal from one parent and an insertion under another.
        let (red, blue, mover) = (by_id(&doc, "red"), by_id(&doc, "blue"), by_id(&doc, "mover"));
        doc.detach(mover);
        doc.append_child(blue, mover);
        let r = restyle_mutations(
            &doc,
            &stylist,
            &vp,
            &states,
            &mut styles,
            &deps,
            &[],
            &[TreeChange { parent: red, inserted: vec![] }, TreeChange { parent: blue, inserted: vec![mover] }],
        );
        let full = compute_styles(&doc, &stylist, &vp);
        for (id, s) in full.iter() {
            assert_eq!(**s, *styles[id], "move: element {id:?}");
        }
        assert!(r.repaint);
    }

    #[test]
    fn hover_states_apply_and_incremental_restyle_matches_full() {
        let doc = parse_html(b"<div><p><a href=x>l</a> <span>s</span></p><p>other</p></div>");
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse(
            "a:hover { background-color: red } p:hover span { color: blue } a:focus { font-weight: bold } div:active { --x: 1 }",
            Origin::Author,
        )));
        let vp = Viewport::default();
        let (a, span) = (find(&doc, "a"), find(&doc, "span"));
        let mut styles = compute_styles(&doc, &stylist, &vp);
        assert_eq!(styles[a].background_color.to_rgba8(), [0, 0, 0, 0]);

        let mut states = ElementStates::default();
        let mut changed = states.set_chain(&doc, Some(a), ElementStates::HOVER);
        changed.extend(states.set_single(Some(a), ElementStates::FOCUS));
        let full = compute_styles_with(&doc, &stylist, &vp, &states);
        assert_eq!(full[a].background_color.to_rgba8(), [255, 0, 0, 255]);
        assert_eq!(full[a].font_weight, 700);
        assert_eq!(full[span].color.to_rgba8(), [0, 0, 255, 255]);

        let deps = stylist.interaction_deps();
        assert_eq!(deps.hover, Reach::Subtree);
        let r = restyle(&doc, &stylist, &vp, &states, &mut styles, StateChange { changed: &changed, state: StateKind::Hover, deps: &deps });
        assert!(r.moved, "bold moves text");
        assert!(r.repaint);
        for (id, s) in full.iter() {
            assert_eq!(**s, *styles[id]);
        }
        let r = restyle(&doc, &stylist, &vp, &states, &mut styles, StateChange { changed: &changed, state: StateKind::Hover, deps: &deps });
        assert!(!r.moved && !r.repaint, "nothing left to change");

        // Leaving: the same roots, back to the plain styles; only colours
        // change (the bold stays with the focus), so no layout.
        let changed = states.set_chain(&doc, None, ElementStates::HOVER);
        let r = restyle(&doc, &stylist, &vp, &states, &mut styles, StateChange { changed: &changed, state: StateKind::Hover, deps: &deps });
        assert!(r.repaint && !r.moved, "{r:?}");
        assert_eq!(styles[a].background_color.to_rgba8(), [0, 0, 0, 0]);
        assert_eq!(styles[a].font_weight, 700, "focus is separate from hover");
        assert_eq!(styles[span].color.to_rgba8(), [0, 0, 0, 255]);
    }

    #[test]
    fn subtree_restyle_recomputes_only_subjects_changed_elements_and_inheritors() {
        // Only `.x` and `li` are subjects of combinator selectors; `a`
        // changes state; a's span inherits from it. The second p, its
        // span and the ul must be left alone.
        let doc = parse_html(
            b"<div><p class=x>1</p><p>2<span>s</span></p><ul><li>a</li><li>b</li></ul><a href=x><span>t</span></a></div>",
        );
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse(
            "div:hover .x { color: red } a:hover { color: blue } li:hover + li { color: green }",
            Origin::Author,
        )));
        let deps = stylist.interaction_deps();
        assert_eq!(deps.hover, Reach::Parent);
        assert!(deps.rules.contains(&StateRule {
            state: StateKind::Hover,
            trigger: tag("div"),
            scope: Scope::Subtree(SubjectKey::Class("x".into())),
        }));
        assert!(deps.rules.contains(&StateRule {
            state: StateKind::Hover,
            trigger: tag("li"),
            scope: Scope::Siblings(tag("li")),
        }));
        assert_eq!(deps.rules.len(), 2, "{:?}", deps.rules);

        let vp = Viewport::default();
        let mut styles = compute_styles(&doc, &stylist, &vp);
        let a = find(&doc, "a");
        let mut states = ElementStates::default();
        let changed = states.set_chain(&doc, Some(a), ElementStates::HOVER);
        let full = compute_styles_with(&doc, &stylist, &vp, &states);
        let r = restyle(&doc, &stylist, &vp, &states, &mut styles, StateChange { changed: &changed, state: StateKind::Hover, deps: &deps });
        assert!(r.repaint && !r.moved, "colours only: {r:?}");
        for (id, s) in full.iter() {
            assert_eq!(**s, *styles[id]);
        }
        let span_in_a = doc.children(a).find(|&c| doc.get(c).is_element()).expect("span");
        assert_eq!(styles[span_in_a].color.to_rgba8(), [0, 0, 255, 255], "inherited from the hovered link");
        // The chain html, body, div, a; the div's rule walks its subtree
        // for `.x`; a's change forces its span. The li rule is not
        // triggered: no li changed.
        assert_eq!(r.styled, 6, "recomputed {} elements", r.styled);
    }

    fn tag(t: &str) -> SubjectKey {
        SubjectKey::Tag(LocalName::from(t))
    }

    #[test]
    fn has_in_the_subject_restyles_ancestors_and_earlier_siblings_only() {
        // Hovering `a` (inside the second li) can change: the li (ancestor,
        // `li:has(a:hover)`), the h2 before the list (`h2:has(+ ul a:hover)`
        // is an earlier sibling of an ancestor), and a's span (inherits).
        // Not: the first li, the third li, or the p after the list.
        let doc = parse_html(
            b"<h2>t</h2><ul><li>one</li><li><a href=x><span>two</span></a></li><li>three</li></ul><p>after</p>",
        );
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse(
            "li:has(a:hover) { color: red } h2:has(+ ul a:hover) { color: blue } p { color: green }",
            Origin::Author,
        )));
        let deps = stylist.interaction_deps();
        assert_eq!(deps.hover, Reach::Ancestors);
        assert!(deps.rules.contains(&StateRule {
            state: StateKind::Hover,
            trigger: tag("a"),
            scope: Scope::Above(tag("li")),
        }));
        assert!(deps.rules.contains(&StateRule {
            state: StateKind::Hover,
            trigger: tag("a"),
            scope: Scope::Above(tag("h2")),
        }));

        let vp = Viewport::default();
        let mut styles = compute_styles(&doc, &stylist, &vp);
        let a = find(&doc, "a");
        let mut states = ElementStates::default();
        let changed = states.set_chain(&doc, Some(a), ElementStates::HOVER);
        let full = compute_styles_with(&doc, &stylist, &vp, &states);
        let r = restyle(
            &doc,
            &stylist,
            &vp,
            &states,
            &mut styles,
            StateChange { changed: &changed, state: StateKind::Hover, deps: &deps },
        );
        assert!(r.repaint && !r.moved);
        for (id, s) in full.iter() {
            assert_eq!(**s, *styles[id]);
        }
        let h2 = find(&doc, "h2");
        assert_eq!(styles[h2].color.to_rgba8(), [0, 0, 255, 255]);
        let li = doc.parent(a).expect("li");
        assert_eq!(styles[li].color.to_rgba8(), [255, 0, 0, 255]);
        // Recomputed: the chain html, body, ul, li, a; the h2 candidate;
        // and the li's change forces its subtree (a again, span).
        assert!(r.styled <= 8, "recomputed {} elements", r.styled);
    }

    #[test]
    fn has_left_of_a_combinator_restyles_the_scope_subtree_only() {
        // Hovering the link: the first `.menu` is an earlier sibling of
        // it, so its subtree is in scope (`:has(~ a:hover)`), and the
        // `.item` there turns red. The second `.menu` after the link and
        // the `.item` outside any menu are untouched.
        let doc = parse_html(
            b"<div class=menu><span class=item>a</span><b>x</b></div><a href=x>link</a>\
              <div class=menu><span class=item>b</span></div><p class=item>c</p>",
        );
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse(
            ".menu:has(~ a:hover) .item { color: red }",
            Origin::Author,
        )));
        let deps = stylist.interaction_deps();
        assert_eq!(deps.hover, Reach::Document);
        assert_eq!(
            deps.rules,
            vec![StateRule {
                state: StateKind::Hover,
                trigger: tag("a"),
                scope: Scope::AboveSubtree {
                    has: SubjectKey::Class("menu".into()),
                    subject: SubjectKey::Class("item".into()),
                },
            }]
        );
        let vp = Viewport::default();
        let mut styles = compute_styles(&doc, &stylist, &vp);
        let a = find(&doc, "a");
        let mut states = ElementStates::default();
        let changed = states.set_chain(&doc, Some(a), ElementStates::HOVER);
        let full = compute_styles_with(&doc, &stylist, &vp, &states);
        let r = restyle(
            &doc,
            &stylist,
            &vp,
            &states,
            &mut styles,
            StateChange { changed: &changed, state: StateKind::Hover, deps: &deps },
        );
        assert!(r.repaint && !r.moved);
        for (id, s) in full.iter() {
            assert_eq!(**s, *styles[id]);
        }
        let first_item = find(&doc, "span");
        assert_eq!(styles[first_item].color.to_rgba8(), [255, 0, 0, 255]);
        // Chain html, body, a; the first menu's subtree: item only (b is
        // no subject); the second menu and the p are never visited.
        assert!(r.styled <= 6, "recomputed {} elements", r.styled);
    }

    #[test]
    fn universal_subject_recomputes_the_subtree() {
        let doc = parse_html(b"<div><p>1</p><p>2</p></div>");
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse("div:hover * { color: red }", Origin::Author)));
        let deps = stylist.interaction_deps();
        assert_eq!(
            deps.rules,
            vec![StateRule {
                state: StateKind::Hover,
                trigger: tag("div"),
                scope: Scope::Subtree(SubjectKey::Universal),
            }]
        );
        let vp = Viewport::default();
        let mut styles = compute_styles(&doc, &stylist, &vp);
        let div = find(&doc, "div");
        let mut states = ElementStates::default();
        let changed = states.set_chain(&doc, Some(div), ElementStates::HOVER);
        let r = restyle(&doc, &stylist, &vp, &states, &mut styles, StateChange { changed: &changed, state: StateKind::Hover, deps: &deps });
        assert!(r.repaint && !r.moved);
        for p in doc.children(div).filter(|&c| doc.get(c).is_element()) {
            assert_eq!(styles[p].color.to_rgba8(), [255, 0, 0, 255]);
        }
    }

    #[test]
    fn element_reach_still_propagates_inheritance() {
        let doc = parse_html(b"<a href=x><span>t</span></a>");
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse("a:hover { color: red }", Origin::Author)));
        let deps = stylist.interaction_deps();
        assert_eq!(deps.hover, Reach::Element);
        assert!(deps.rules.is_empty());
        let vp = Viewport::default();
        let mut styles = compute_styles(&doc, &stylist, &vp);
        let (a, span) = (find(&doc, "a"), find(&doc, "span"));
        let mut states = ElementStates::default();
        let changed = states.set_chain(&doc, Some(a), ElementStates::HOVER);
        let r = restyle(&doc, &stylist, &vp, &states, &mut styles, StateChange { changed: &changed, state: StateKind::Hover, deps: &deps });
        assert!(r.repaint && !r.moved);
        assert_eq!(styles[span].color.to_rgba8(), [255, 0, 0, 255]);
    }

    #[test]
    fn restyle_tells_paint_only_changes_from_layout_changes() {
        // A hover that changes a background is paint-only; one that
        // changes padding, a font or an underline moves or repaints as
        // browsers classify them (an underline is painted, not laid out).
        let doc = parse_html(b"<p><a href=x>one</a> <b>two</b> <i>three</i> <u>four</u></p>");
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse(
            "a:hover { background: red; color: white; text-decoration: underline; opacity: 0.5 } b:hover { padding: 2px } i:hover { font-weight: bold } u:hover { visibility: hidden }",
            Origin::Author,
        )));
        let vp = Viewport::default();
        let deps = stylist.interaction_deps();
        let mut styles = compute_styles(&doc, &stylist, &vp);
        let hover = |tag: &str, states: &mut ElementStates, styles: &mut StyleMap| {
            let changed = states.set_chain(&doc, Some(find(&doc, tag)), ElementStates::HOVER);
            restyle(&doc, &stylist, &vp, states, styles, StateChange { changed: &changed, state: StateKind::Hover, deps: &deps })
        };
        let mut states = ElementStates::default();
        // Paint-only in and out: `a` gains, then loses its hover to `u`.
        let r = hover("a", &mut states, &mut styles);
        assert!(r.repaint && !r.moved, "{r:?}");
        let r = hover("u", &mut states, &mut styles);
        assert!(r.repaint && !r.moved, "{r:?}");
        // Padding, then bold (and `b` losing its padding): layout.
        let r = hover("b", &mut states, &mut styles);
        assert!(r.moved, "{r:?}");
        let r = hover("i", &mut states, &mut styles);
        assert!(r.moved, "{r:?}");
    }

    #[test]
    fn interaction_deps_reach() {
        let deps = |css: &str| {
            let mut st = Stylist::new();
            st.add_sheet(Arc::new(Stylesheet::parse(css, Origin::Author)));
            st.interaction_deps()
        };
        assert_eq!(deps("p { color: red }").hover, Reach::None);
        assert_eq!(deps("a:hover { color: red }").hover, Reach::Element);
        let d = deps("li:hover > ul, a:active { color: red }");
        assert_eq!((d.hover, d.active), (Reach::Subtree, Reach::Element));
        assert_eq!(deps("a:hover + .tip { }").hover, Reach::Parent);
        assert_eq!(deps("nav:hover li ~ li { }").hover, Reach::Parent);
        let class = |c: &str| SubjectKey::Class(c.into());
        let rule = |state, trigger, scope| StateRule { state, trigger, scope };
        let d = deps("div:has(a:hover) { }");
        assert_eq!(d.hover, Reach::Ancestors);
        assert_eq!(d.rules, vec![rule(StateKind::Hover, tag("a"), Scope::Above(tag("div")))]);
        let d = deps(".menu:has(:hover) .item { }");
        assert_eq!(d.hover, Reach::Document);
        assert_eq!(
            d.rules,
            vec![rule(
                StateKind::Hover,
                SubjectKey::Universal,
                Scope::AboveSubtree { has: class("menu"), subject: class("item") }
            )]
        );
        let d = deps("#map:has(tr[data-x]:hover) svg .rir { }");
        assert_eq!(
            d.rules,
            vec![rule(
                StateKind::Hover,
                tag("tr"),
                Scope::AboveSubtree { has: SubjectKey::Id("map".into()), subject: class("rir") }
            )]
        );
        assert!(deps(".a:has(.b) .c { }").rules.is_empty(), "no state inside");
        let d = deps(":is(a:focus, .x) span { }");
        assert_eq!(d.focus, Reach::Subtree);
        assert_eq!(d.rules, vec![rule(StateKind::Focus, tag("a"), Scope::Subtree(tag("span")))]);
        // A keyless nested subject is the element of the compound around it.
        let d = deps(".k:not(:hover) > b { }");
        assert_eq!(d.rules, vec![rule(StateKind::Hover, class("k"), Scope::Subtree(tag("b")))]);
        let d = deps("#m:hover .item, .n:hover > b.c { }");
        assert_eq!(
            d.rules,
            vec![
                rule(StateKind::Hover, SubjectKey::Id("m".into()), Scope::Subtree(class("item"))),
                rule(StateKind::Hover, class("n"), Scope::Subtree(class("c"))),
            ]
        );
        assert!(deps("a:hover, .x:focus { }").rules.is_empty(), "no combinator, no rule");
        // A pseudo-element does not end the subject compound, and a
        // `:has()` without a state inside is not a state dependency.
        let d = deps(".m:hover > .n::after, .q:has(.r):active + .s::before { }");
        assert_eq!(
            d.rules,
            vec![
                rule(StateKind::Hover, class("m"), Scope::Subtree(class("n"))),
                rule(StateKind::Active, class("q"), Scope::Siblings(class("s"))),
            ]
        );
        assert!(deps("a:has(+ .x)::after { }").rules.is_empty());
        assert_eq!(deps("a:has(+ .x)::after { }").hover, Reach::None);
        assert_eq!(deps("@media (min-width: 1px) { .x:not(:focus-within) { } }").focus, Reach::Element);
        assert_eq!(deps("h2:target { color: red }").target, Reach::Element);
        assert_eq!(ua_stylesheet().origin, Origin::UserAgent);
    }

    #[test]
    fn cycle_falls_back_and_important_custom_wins() {
        let (doc, styles) = styles_for(
            "<p>t</p>",
            ":root { --a: var(--b); --b: var(--a) } p { margin-top: var(--a, 5px); --x: 1px !important; --x: 9px; padding-top: var(--x) }",
        );
        let p = find(&doc, "p");
        assert_eq!(styles[p].margin.top, crate::values::ComputedLpAuto::Px(5.0));
        assert_eq!(styles[p].padding.top, crate::values::ComputedLp::Px(1.0));
    }
}
