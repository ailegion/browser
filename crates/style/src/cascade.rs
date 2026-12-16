//! The cascade: collect matching declarations per element, order them, and
//! compute styles for the whole document.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use browser_dom::{Document, NodeId};
use html5ever::LocalName;
use selectors::context::{
    MatchingContext, MatchingForInvalidation, MatchingMode, NeedsSelectorFlags, QuirksMode,
    SelectorCaches,
};
use selectors::matching::matches_selector;
use selectors::parser::{Combinator, Component, NthSelectorData, NthType, Selector};
use slotmap::SecondaryMap;

use crate::computed::{ComputedStyle, DeclaredValues, PseudoStyles, Viewport, compute};
use crate::content::ComputedContent;
use crate::custom::{expand_pending, resolve_customs};
use crate::properties::{CustomValue, Declaration, DeclaredValue};
use crate::selector_impl::{BrowserSelectors, ElementRef, PseudoClass, PseudoElement};
use crate::state::{
    EMPTY_FEATURE, ElementStates, Feature, HasRule, InteractionDeps, MutationRule, NO_STATES, Reach, Scope, StateKind, StateRule,
    StructuralRules, SubjectKey, SubjectKeys,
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
    let mut restyler = Restyler::new(doc, stylist, viewport, states);
    restyler.walk(root, &mut styles, None);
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
    let mut plan = Plan::new(doc);
    for &e in changed {
        plan.must.insert(e);
        if let Some(element) = doc.element(e) {
            plan.scopes(e, deps.rules_for(state).filter(|r| r.trigger.matches(element)).map(|r| &r.scope));
        }
    }
    plan.run(stylist, viewport, states, styles)
}

/// One element's DOM change: the classes, id and attributes that changed
/// on it (added, removed or given another value).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureChange {
    pub element: NodeId,
    pub features: Vec<Feature>,
}

/// A change to `parent`'s children: some removed, the `inserted` roots
/// placed (new or moved), or a child's text changed (both lists empty).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeChange {
    pub parent: NodeId,
    pub inserted: Vec<NodeId>,
    /// Where each removed element was. When every child was replaced, one
    /// empty gap says so: no sibling is left to notice.
    pub removed: Vec<SiblingGap>,
}

/// Where an element was taken out: the elements next to it just before.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SiblingGap {
    pub prev: Option<NodeId>,
    pub next: Option<NodeId>,
}

/// The gap `node` leaves when it is taken out of its parent now; `None`
/// for a node that is no element (no selector counts it) or has no parent.
pub fn sibling_gap(doc: &Document, node: NodeId) -> Option<SiblingGap> {
    doc.element(node)?;
    doc.parent(node)?;
    let find = |step: &dyn Fn(NodeId) -> Option<NodeId>| {
        let mut cur = step(node);
        while let Some(n) = cur.filter(|&n| !doc.get(n).is_element()) {
            cur = step(n);
        }
        cur
    };
    Some(SiblingGap {
        prev: find(&|n| doc.prev_sibling(n)),
        next: find(&|n| doc.next_sibling(n)),
    })
}

/// Recompute, in place, the styles DOM changes to classes, ids and
/// attributes can affect: each changed element; for each rule of a
/// changed feature whose trigger matches the element, the elements its
/// scope names; and the descendants of any element whose computed style
/// did change. A `style` attribute change is a change of the element
/// itself. Tree changes restyle the inserted subtrees whole; the siblings
/// whose place or neighbours changed, as far as a selector looks at that,
/// and what those reach; what a parent's emptiness reaches; and the
/// `:has()` elements above and beside.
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
    let mut plan = Plan::new(doc);
    for c in changes {
        plan.features(c.element, &c.features, deps);
        // An element with a `dir` is left out of what an enclosing
        // `dir=auto` reads: gaining or losing one changes that.
        if doc.contains(c.element) && c.features.iter().any(|f| matches!(f, Feature::Attr(a) if a == "dir")) {
            plan.auto_direction(doc.parent(c.element), deps);
        }
    }
    for t in trees.iter().filter(|t| doc.contains(t.parent) && doc.is_connected(t.parent)) {
        plan.tree(t, deps);
    }
    plan.run(stylist, viewport, states, styles)
}

/// What an incremental restyle looks at, gathered from the changes first
/// and then done in one pass that visits no element twice.
struct Plan<'a> {
    doc: &'a Document,
    /// Elements to recompute whatever their key.
    must: HashSet<NodeId>,
    /// Elements whose subtree (they included) holds elements to recompute,
    /// with the keys of those.
    walks: HashMap<NodeId, SubjectKeys>,
    /// The same for an element's subtree and its later siblings'.
    later: HashMap<NodeId, SubjectKeys>,
}

impl<'a> Plan<'a> {
    fn new(doc: &'a Document) -> Self {
        Self {
            doc,
            must: HashSet::new(),
            walks: HashMap::new(),
            later: HashMap::new(),
        }
    }

    /// The parent element, or `n` itself for the root element.
    fn parent_of(&self, n: NodeId) -> NodeId {
        self.doc.parent(n).filter(|&p| self.doc.get(p).is_element()).unwrap_or(n)
    }

    /// `element` changed in `features`: it, and what their rules name.
    fn features(&mut self, element: NodeId, features: &[Feature], deps: &InteractionDeps) {
        let Some(e) = self.doc.element(element) else { return };
        self.must.insert(element);
        // A key naming a changed feature counts as matching: the element
        // may have just lost that class, id or attribute.
        let changed_key = |key: &SubjectKey| match key {
            SubjectKey::Class(n) => features.iter().any(|f| matches!(f, Feature::Class(x) if x == n)),
            SubjectKey::Id(n) => features.iter().any(|f| matches!(f, Feature::Id(x) if x == n)),
            SubjectKey::Attr(n) => features.iter().any(|f| matches!(f, Feature::Attr(x) if **x == **n)),
            _ => false,
        };
        let found = features
            .iter()
            .filter_map(|f| deps.mutation.get(f))
            .flatten()
            .filter(|r| r.trigger.matches(e) || changed_key(&r.trigger))
            .map(|r| &r.scope);
        self.scopes(element, found);
    }

    /// The elements `scopes` name, as seen from `e`.
    fn scopes<'s>(&mut self, e: NodeId, scopes: impl Iterator<Item = &'s Scope>) {
        // Where the element of a `:has()` with `e` inside can be, found
        // once for all the scopes that ask.
        let mut above: Option<Vec<NodeId>> = None;
        for scope in scopes {
            match scope {
                Scope::Subtree(key) => self.walks.entry(e).or_default().insert(key.clone()),
                Scope::Siblings(key) => self.later.entry(e).or_default().insert(key.clone()),
                Scope::Above(_) | Scope::AboveSubtree { .. } | Scope::AboveSiblings { .. } => {
                    let candidates = above.get_or_insert_with(|| ancestors_and_earlier_siblings(self.doc, e));
                    self.above(candidates, scope, false);
                }
                Scope::Widened(inner) => match &**inner {
                    Scope::Subtree(key) | Scope::Siblings(key) => {
                        let parent = self.parent_of(e);
                        self.walks.entry(parent).or_default().insert(key.clone());
                    }
                    inner => {
                        let mut last = e;
                        while let Some(n) = self.doc.next_sibling(last) {
                            last = n;
                        }
                        let candidates = ancestors_and_earlier_siblings(self.doc, last);
                        self.above(&candidates, inner, true);
                    }
                },
            }
        }
    }

    /// What a `:has()` scope names when its element is among `candidates`;
    /// `wide` when the subjects are on either side of it.
    fn above(&mut self, candidates: &[NodeId], scope: &Scope, wide: bool) {
        let (Scope::Above(has) | Scope::AboveSubtree { has, .. } | Scope::AboveSiblings { has, .. }) = scope else { return };
        for &c in candidates {
            if !self.doc.element(c).is_some_and(|e| has.matches(e)) {
                continue;
            }
            match scope {
                Scope::AboveSubtree { subject, .. } => self.walks.entry(c).or_default().insert(subject.clone()),
                Scope::AboveSiblings { subject, .. } if wide => {
                    let parent = self.parent_of(c);
                    self.walks.entry(parent).or_default().insert(subject.clone());
                }
                Scope::AboveSiblings { subject, .. } => self.later.entry(c).or_default().insert(subject.clone()),
                _ => {
                    self.must.insert(c);
                }
            }
        }
    }

    /// A change to the children of `t.parent`, which is connected.
    fn tree(&mut self, t: &TreeChange, deps: &InteractionDeps) {
        let doc = self.doc;
        // Inserted subtrees: new to the page, or under another parent.
        let mut inserted: HashSet<NodeId> = HashSet::new();
        for &n in &t.inserted {
            if doc.contains(n) && doc.element(n).is_some() && doc.is_connected(n) {
                self.walks.entry(n).or_default().universal = true;
                if doc.parent(n) == Some(t.parent) {
                    inserted.insert(n);
                }
            }
        }
        if !deps.structural.is_empty() && (!inserted.is_empty() || !t.removed.is_empty()) {
            self.siblings(t, &inserted, &deps.structural);
        }
        let Some(parent) = doc.element(t.parent) else { return };
        // `:empty`: it may have changed unless an element that was there
        // all along keeps the parent non-empty.
        if !doc.children(t.parent).any(|c| doc.get(c).is_element() && !inserted.contains(&c)) {
            let feature = Feature::Attr(EMPTY_FEATURE.to_owned());
            if let Some(rules) = deps.mutation.get(&feature) {
                self.scopes(t.parent, rules.iter().filter(|r| r.trigger.matches(parent)).map(|r| &r.scope));
            }
            if deps.empty.matches(parent) {
                self.must.insert(t.parent);
            }
        }
        self.has(t, &inserted, deps);
        // What an element takes from its text or its children without a
        // selector naming them: the direction of `dir=auto`, and which
        // legend of a disabled fieldset is the first.
        self.auto_direction(Some(t.parent), deps);
        if parent.is_html() && &*parent.name.local == "fieldset" && parent.attr("disabled").is_some() {
            self.features(t.parent, &[Feature::Attr("disabled".to_owned())], deps);
        }
    }

    /// The text below `from` changed for the element that takes its
    /// direction from it, if one does: the nearest from `from` up with a
    /// `dir` (or a `bdi`), when that is automatic.
    fn auto_direction(&mut self, from: Option<NodeId>, deps: &InteractionDeps) {
        let doc = self.doc;
        let mut cur = from;
        while let Some(n) = cur
            && let Some(e) = doc.element(n)
        {
            let dir = e.attr("dir");
            let bdi = e.is_html() && &*e.name.local == "bdi";
            if dir.is_some() || bdi {
                if dir.map_or(bdi, |d| d.eq_ignore_ascii_case("auto")) {
                    self.features(n, &[Feature::Attr("dir".to_owned())], deps);
                }
                return;
            }
            cur = doc.parent(n);
        }
    }

    /// The children of `t.parent` that were there before and have another
    /// neighbour or place now, as far as a selector looks at it. An
    /// element has another one before it exactly when something was
    /// inserted or taken out right before it, and any change before it
    /// when one was made anywhere before it; a gap whose neighbour is gone
    /// too goes on in that neighbour's own gap.
    fn siblings(&mut self, t: &TreeChange, inserted: &HashSet<NodeId>, rules: &StructuralRules) {
        let doc = self.doc;
        let children: Vec<NodeId> = doc.children(t.parent).filter(|&c| doc.get(c).is_element()).collect();
        let mut pass = |gaps: HashSet<NodeId>, order: &mut dyn Iterator<Item = NodeId>, near: &crate::state::KeyMap<Option<Scope>>, far: &crate::state::KeyMap<Option<Scope>>| {
            if near.is_empty() && far.is_empty() {
                return;
            }
            let (mut adjacent, mut any) = (false, false);
            for c in order {
                if gaps.contains(&c) {
                    (adjacent, any) = (true, true);
                }
                if inserted.contains(&c) {
                    (adjacent, any) = (true, true);
                    continue;
                }
                let Some(element) = doc.element(c) else { continue };
                let near = adjacent.then(|| near.matching(element)).into_iter().flatten();
                let far = any.then(|| far.matching(element)).into_iter().flatten();
                let mut found: Vec<&Scope> = Vec::new();
                for scope in near.chain(far) {
                    match scope {
                        Some(s) => found.push(s),
                        None => {
                            self.must.insert(c);
                        }
                    }
                }
                self.scopes(c, found.into_iter());
                adjacent = false;
            }
        };
        let next = t.removed.iter().filter_map(|g| g.next).collect();
        pass(next, &mut children.iter().copied(), &rules.next, &rules.later);
        let prev = t.removed.iter().filter_map(|g| g.prev).collect();
        pass(prev, &mut children.iter().rev().copied(), &rules.prev, &rules.earlier);
    }

    /// The `:has()` elements a change to the children of `t.parent` can
    /// make match or not: above it, and among the children for an argument
    /// with a sibling combinator.
    fn has(&mut self, t: &TreeChange, inserted: &HashSet<NodeId>, deps: &InteractionDeps) {
        if deps.has.is_empty() {
            return;
        }
        let doc = self.doc;
        let brought = |key: &SubjectKey| {
            inserted.iter().any(|&n| {
                std::iter::once(n).chain(doc.descendants(n)).any(|d| doc.element(d).is_some_and(|e| key.matches(e)))
            })
        };
        let mut known: Vec<(&SubjectKey, bool)> = Vec::new();
        let mut above: Option<Vec<NodeId>> = None;
        let mut beside: Option<Vec<NodeId>> = None;
        for rule in &deps.has {
            let matters = !t.removed.is_empty()
                || match &rule.needs {
                    None => true,
                    Some(key) => match known.iter().find(|(k, _)| *k == key) {
                        Some(&(_, brings)) => brings,
                        None => {
                            let brings = brought(key);
                            known.push((key, brings));
                            brings
                        }
                    },
                };
            if !matters {
                continue;
            }
            let (scope, wide) = match &rule.scope {
                Scope::Widened(inner) => (&**inner, true),
                scope => (scope, false),
            };
            let above = above.get_or_insert_with(|| ancestors_and_earlier_siblings(doc, t.parent));
            self.above(above, scope, wide);
            if wide {
                // The scope may start at any sibling of the parent.
                let mut last = t.parent;
                while let Some(n) = doc.next_sibling(last) {
                    last = n;
                }
                let all = ancestors_and_earlier_siblings(doc, last);
                self.above(&all, scope, true);
            }
            if rule.sideways || wide {
                let beside = beside.get_or_insert_with(|| doc.children(t.parent).filter(|&c| doc.get(c).is_element()).collect());
                self.above(beside, scope, wide);
            }
        }
    }

    /// Recompute what was gathered: from the top down, each element once.
    /// Below a walked element the elements with its keys are recomputed;
    /// below an element whose style changed, every child, since it may
    /// inherit from it.
    fn run(self, stylist: &Stylist, viewport: &Viewport, states: &ElementStates, styles: &mut StyleMap) -> Restyled {
        let doc = self.doc;
        let mut marks: HashMap<NodeId, Mark> = HashMap::new();
        for e in self.must {
            if doc.contains(e) {
                marks.entry(e).or_default().must = true;
            }
        }
        for (n, keys) in self.walks {
            marks.entry(n).or_default().keys.push(Rc::new(keys));
        }
        // One walk from the earliest of the siblings that asked on, for
        // all that asked under one parent.
        let mut later: HashMap<Option<NodeId>, (HashSet<NodeId>, SubjectKeys)> = HashMap::new();
        for (e, keys) in self.later {
            let group = later.entry(doc.parent(e)).or_default();
            group.0.insert(e);
            group.1.extend(&keys);
        }
        for (parent, (from, keys)) in later {
            let keys = Rc::new(keys);
            match parent {
                Some(p) => {
                    for c in doc.children(p).skip_while(|c| !from.contains(c)).filter(|&c| doc.get(c).is_element()) {
                        marks.entry(c).or_default().keys.push(keys.clone());
                    }
                }
                None => {
                    for e in from {
                        marks.entry(e).or_default().keys.push(keys.clone());
                    }
                }
            }
        }
        if marks.is_empty() {
            return Restyled::default();
        }
        let mut tops: Vec<(usize, NodeId)> = marks.keys().map(|&n| (depth(doc, n), n)).collect();
        tops.sort_unstable();
        let mut restyler = Restyler::new(doc, stylist, viewport, states);
        let mut result = Restyled::default();
        for (_, top) in tops {
            if marks.get(&top).is_some_and(|m| m.done) {
                continue;
            }
            let (changed, moved) = restyler.walk(top, styles, Some(&mut marks));
            result.repaint |= changed;
            result.moved |= moved;
        }
        result.styled = restyler.styled;
        result.changed = std::mem::take(&mut restyler.changed);
        result
    }
}

/// What a `Plan` asks of one element.
#[derive(Default)]
struct Mark {
    must: bool,
    /// The keys to look for in its subtree (itself included).
    keys: Vec<Rc<SubjectKeys>>,
    /// The pass came by.
    done: bool,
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
            styled: 0,
            changed: Vec::new(),
        }
    }

    /// Style `root` and below it, in pre-order so parents are computed
    /// before children: every element without `marks`; with them, the
    /// marked elements, those whose key a marked element above them asks
    /// for, those with no style yet, and every child of an element whose
    /// style changed. Returns whether any style changed, and whether a
    /// layout-affecting value did.
    fn walk(&mut self, root: NodeId, styles: &mut StyleMap, mut marks: Option<&mut HashMap<NodeId, Mark>>) -> (bool, bool) {
        let doc = self.doc;
        let doc_root = doc.document_element();
        let mut changed = false;
        let mut moved = false;
        // The key sets in force, each linked to the ones above it; 0 is
        // none.
        let mut sets: Vec<(Rc<SubjectKeys>, usize)> = Vec::new();
        // (element, parent's style changed, key sets)
        let mut stack = vec![(root, false, 0usize)];
        while let Some((id, forced, mut set)) = stack.pop() {
            let Some(element) = doc.element(id) else { continue };
            let recompute = match &mut marks {
                None => true,
                Some(marks) => {
                    let mut must = forced;
                    if let Some(mark) = marks.get_mut(&id) {
                        mark.done = true;
                        must |= mark.must;
                        for keys in &mark.keys {
                            sets.push((keys.clone(), set));
                            set = sets.len();
                        }
                    }
                    let mut at = set;
                    while !must && at != 0 {
                        let (keys, above) = &sets[at - 1];
                        must = keys.matches(element);
                        at = *above;
                    }
                    must || !styles.contains_key(id)
                }
            };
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
                    // `rem` lengths anywhere in the document follow the
                    // root's font size: every element is recomputed.
                    if is_root && marks.is_some() && old.is_none_or(|old| old.font_size != computed.font_size) {
                        sets.push((Rc::new(SubjectKeys::all()), set));
                        set = sets.len();
                    }
                    moved |= old.is_none_or(|old| old.layout_differs(&computed));
                    styles.insert(id, Arc::new(computed));
                    changed = true;
                    changed_here = true;
                    self.changed.push(id);
                }
            }
            if marks.is_none() || set != 0 || changed_here {
                // `display: none` subtrees still get styles (cheap, and
                // needed if a later change shows them).
                let kids: Vec<NodeId> = doc.children(id).filter(|&c| doc.get(c).is_element()).collect();
                for c in kids.into_iter().rev() {
                    stack.push((c, changed_here, set));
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
    let mut restyler = Restyler::new(doc, stylist, viewport, states);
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
                                nth_of: false,
                                nested: false,
                                outside: None,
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
    /// Inside a `:has()`: the key of the element carrying it, and that
    /// element's own reach (it is the subject, or left of a combinator).
    has: Option<(SubjectKey, Reach)>,
    /// Inside the `of S` of an `:nth-child()`: what matches is counted
    /// from either side.
    nth_of: bool,
    /// In a selector list nested in a `:has()` argument (`:is()`, `:not()`,
    /// `of S`): its combinators, unlike the argument's own, may lead out of
    /// the element carrying the `:has()`.
    nested: bool,
    /// How they led out so far: the element a compound is about may be
    /// above that element (`Subtree`), or before it or one above it too
    /// (`Parent`). `None` while it is surely within.
    outside: Option<Reach>,
}

impl ScanCtx {
    /// For a selector list nested in a compound.
    fn nest(&self, nth_of: bool, outside: Option<Reach>) -> Self {
        Self {
            subject: self.subject.clone(),
            has: self.has.clone(),
            nth_of: self.nth_of || nth_of,
            nested: self.has.is_some(),
            outside,
        }
    }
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
    let mut outside = ctx.outside;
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
                        for scope in other_scopes(ctx, reach, outside) {
                            add(MutationRule {
                                trigger: if from_ancestor { SubjectKey::Universal } else { trigger.clone() },
                                scope,
                            });
                        }
                    }
                    let Some(state) = state else { continue };
                    let r = deps.reach_mut(state);
                    *r = (*r).max(reach);
                    for scope in other_scopes(ctx, reach, outside) {
                        deps.rules.push(StateRule {
                            state,
                            trigger: trigger.clone(),
                            scope,
                        });
                    }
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
                    for scope in other_scopes(ctx, reach, outside) {
                        let rules = deps.mutation.entry(feature.clone()).or_default();
                        let rule = MutationRule {
                            trigger: trigger.clone(),
                            scope,
                        };
                        if !rules.contains(&rule) {
                            rules.push(rule);
                        }
                    }
                }
                Component::Is(list) | Component::Where(list) | Component::Negation(list) => {
                    let inner = ctx.nest(false, outside);
                    for s in list.slice() {
                        scan_selector(s.iter_raw_match_order(), reach, deps, &inner, Some(&trigger));
                    }
                }
                // An element's place among its siblings: inserting or
                // removing a sibling changes it.
                Component::Nth(data) => structural_rule(deps, data, false, &trigger, ctx, reach, outside),
                // `:nth-child(… of S)` also counts siblings matching `S`: a
                // feature `S` tests changing on a sibling counts too (any
                // sibling, whatever the compound around asks).
                Component::NthOf(data) => {
                    structural_rule(deps, data.nth_data(), true, &trigger, ctx, reach, outside);
                    let inner = ctx.nest(true, outside.map(|r| r.max(Reach::Parent)));
                    for s in data.selectors() {
                        scan_selector(s.iter_raw_match_order(), reach.max(Reach::Parent), deps, &inner, None);
                    }
                }
                Component::Empty => {
                    let scopes = other_scopes(ctx, reach, outside);
                    if scopes.is_empty() {
                        deps.empty.insert(trigger.clone());
                    }
                    for scope in scopes {
                        let rules = deps.mutation.entry(Feature::Attr(EMPTY_FEATURE.to_owned())).or_default();
                        let rule = MutationRule {
                            trigger: trigger.clone(),
                            scope,
                        };
                        if !rules.contains(&rule) {
                            rules.push(rule);
                        }
                    }
                }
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
                            let inner = ScanCtx {
                                subject: ctx.subject.clone(),
                                has: Some((trigger.clone(), reach)),
                                nth_of: ctx.nth_of,
                                nested: false,
                                outside: None,
                            };
                            if let Some(scope) = other_scope(&inner, reach) {
                                for rs in list.iter() {
                                    let (needs, sideways) = has_argument(&rs.selector);
                                    let rule = HasRule {
                                        scope: scope.clone(),
                                        needs,
                                        sideways,
                                    };
                                    if !deps.has.contains(&rule) {
                                        deps.has.push(rule);
                                    }
                                }
                            }
                            Some(inner)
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
            // which elements are before this one.
            for scope in sibling_scopes(ctx, reach, outside) {
                match comb {
                    Combinator::NextSibling => deps.structural.next.insert(&trigger, scope),
                    Combinator::LaterSibling => deps.structural.later.insert(&trigger, scope),
                    _ => {}
                }
            }
            let crossed = match comb {
                Combinator::Child | Combinator::Descendant => Reach::Subtree,
                Combinator::NextSibling | Combinator::LaterSibling => Reach::Parent,
                _ => Reach::None,
            };
            reach = reach.max(crossed);
            if ctx.nested {
                outside = outside.max(Some(crossed));
            }
        }
    }
}

/// Record a compound with a position pseudo-class (`:first-child`,
/// `:nth-last-of-type()`, …): which siblings it looks at, and what its
/// element's matching differently affects. With `of_selector` even the first
/// one counted may be far away.
fn structural_rule(deps: &mut InteractionDeps, data: &NthSelectorData, of_selector: bool, trigger: &SubjectKey, ctx: &ScanCtx, reach: Reach, outside: Option<Reach>) {
    let rules = &mut deps.structural;
    let first = !of_selector && (data.an_plus_b.0, data.an_plus_b.1) == (0, 1);
    for scope in sibling_scopes(ctx, reach, outside) {
        match data.ty {
            NthType::Child if first => rules.next.insert(trigger, scope),
            NthType::LastChild if first => rules.prev.insert(trigger, scope),
            NthType::OnlyChild => {
                rules.next.insert(trigger, scope.clone());
                rules.prev.insert(trigger, scope);
            }
            NthType::Child | NthType::OfType => rules.later.insert(trigger, scope),
            NthType::LastChild | NthType::LastOfType => rules.earlier.insert(trigger, scope),
            NthType::OnlyOfType => {
                rules.later.insert(trigger, scope.clone());
                rules.earlier.insert(trigger, scope);
            }
        }
    }
}
/// What a `:has()` argument needs an insertion to bring for it to matter
/// (`HasRule::needs`), and whether a sibling combinator is in it.
fn has_argument(selector: &Selector<BrowserSelectors>) -> (Option<SubjectKey>, bool) {
    // Whether every test is of the element's own or of its ancestors.
    fn plain(selector: &Selector<BrowserSelectors>) -> bool {
        selector.iter_raw_match_order().all(|c| match c {
            Component::Combinator(Combinator::NextSibling | Combinator::LaterSibling)
            | Component::Nth(_)
            | Component::NthOf(_)
            | Component::Empty
            | Component::Has(_)
            | Component::NonTSPseudoClass(PseudoClass::Dir(_) | PseudoClass::Disabled | PseudoClass::Enabled) => false,
            Component::Is(list) | Component::Where(list) | Component::Negation(list) => list.slice().iter().all(plain),
            _ => true,
        })
    }
    let sideways = selector
        .iter_raw_match_order()
        .any(|c| matches!(c, Component::Combinator(Combinator::NextSibling | Combinator::LaterSibling)));
    let needs = plain(selector).then(|| {
        let subject: Vec<&Component<BrowserSelectors>> =
            selector.iter_raw_match_order().take_while(|c| !is_tree_combinator(c)).collect();
        compound_key(&subject)
    });
    (needs, sideways)
}

/// Which other elements a change tested by a compound at `reach` can
/// affect: none when the compound is the subject's own (the changed
/// element is recomputed anyway), its descendants, its later siblings, or
/// for one inside a `:has()` the element carrying it (and what that
/// element reaches when the `:has()` is left of a combinator).
fn other_scope(ctx: &ScanCtx, reach: Reach) -> Option<Scope> {
    let scope = match &ctx.has {
        Some((has, Reach::None | Reach::Element)) => Scope::Above(has.clone()),
        Some((has, Reach::Subtree)) => Scope::AboveSubtree {
            has: has.clone(),
            subject: ctx.subject.clone(),
        },
        Some((has, _)) => Scope::AboveSiblings {
            has: has.clone(),
            subject: ctx.subject.clone(),
        },
        None => match reach {
            Reach::None | Reach::Element => return None,
            Reach::Subtree => Scope::Subtree(ctx.subject.clone()),
            Reach::Parent | Reach::Ancestors | Reach::Document => Scope::Siblings(ctx.subject.clone()),
        },
    };
    Some(if ctx.nth_of { Scope::Widened(Box::new(scope)) } else { scope })
}

/// `other_scope`, and when the compound's element may be outside the one
/// carrying the `:has()`, what lies that way: that one is below the changed
/// element or below or among its later siblings, and so is the subject.
fn other_scopes(ctx: &ScanCtx, reach: Reach, outside: Option<Reach>) -> Vec<Scope> {
    let down = outside.filter(|&r| r > Reach::Element).map(|r| {
        let scope = match r {
            Reach::Subtree => Scope::Subtree(ctx.subject.clone()),
            _ => Scope::Siblings(ctx.subject.clone()),
        };
        if ctx.nth_of { Scope::Widened(Box::new(scope)) } else { scope }
    });
    other_scope(ctx, reach).into_iter().chain(down).collect()
}

/// What an element with other siblings affects, for a compound that looks
/// at those (`None`: only itself). Within a `:has()` the rule of that
/// covers it, except for an element that may be outside.
fn sibling_scopes(ctx: &ScanCtx, reach: Reach, outside: Option<Reach>) -> Vec<Option<Scope>> {
    if ctx.has.is_none() {
        return vec![other_scope(ctx, reach)];
    }
    if outside.is_none_or(|r| r <= Reach::Element) {
        return Vec::new();
    }
    other_scopes(ctx, reach, outside).into_iter().map(Some).collect()
}

/// The key of one compound: id, else first class, else tag, else the first
/// attribute it asks for, else universal.
fn compound_key(compound: &[&Component<BrowserSelectors>]) -> SubjectKey {
    let mut id = None;
    let mut class = None;
    let mut tag = None;
    let mut attr = None;
    for c in compound {
        match c {
            Component::ID(i) => id = Some(i.0.to_string()),
            Component::Class(c) if class.is_none() => class = Some(c.0.to_string()),
            Component::LocalName(ln) => tag = Some(ln.lower_name.0.clone()),
            // A name with capitals is another one on HTML elements than on
            // the rest: no key from it (nor from a namespaced one).
            Component::AttributeInNoNamespaceExists { local_name, local_name_lower } if attr.is_none() && local_name.0 == local_name_lower.0 => {
                attr = Some(local_name.0.clone());
            }
            Component::AttributeInNoNamespace { local_name, .. } if attr.is_none() && !local_name.0.bytes().any(|b| b.is_ascii_uppercase()) => {
                attr = Some(local_name.0.clone());
            }
            _ => {}
        }
    }
    if let Some(id) = id {
        SubjectKey::Id(id)
    } else if let Some(class) = class {
        SubjectKey::Class(class)
    } else if let Some(tag) = tag {
        SubjectKey::Tag(tag)
    } else if let Some(attr) = attr {
        SubjectKey::Attr(attr)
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
            // Where every element is before: a removed one leaves a gap.
            let gaps: Vec<(NodeId, NodeId, SiblingGap)> = doc
                .descendants(doc.root())
                .filter_map(|n| Some((n, doc.parent(n)?, sibling_gap(doc, n)?)))
                .collect();
            let (parent, inserted) = f(doc);
            let removed = gaps.iter().filter(|(n, p, _)| *p == parent && doc.parent(*n) != Some(parent)).map(|g| g.2).collect();
            let r = restyle_mutations(doc, &stylist, &vp, &states, &mut styles, &deps, &[], &[TreeChange { parent, inserted, removed }]);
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
        let gap = sibling_gap(&doc, mover).expect("gap");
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
            &[
                TreeChange { parent: red, inserted: vec![], removed: vec![gap] },
                TreeChange { parent: blue, inserted: vec![mover], removed: vec![] },
            ],
        );
        let full = compute_styles(&doc, &stylist, &vp);
        for (id, s) in full.iter() {
            assert_eq!(**s, *styles[id], "move: element {id:?}");
        }
        assert!(r.repaint);
    }

    /// Random DOM changes, one to four per restyle, under selectors of
    /// every kind that looks at siblings, places, emptiness, descendants
    /// and inherited state: every element ends with the style a full
    /// restyle gives it.
    #[test]
    fn random_changes_restyle_as_a_full_restyle_does() {
        const SELECTORS: &[&str] = &[
            ".a + .b", ".a ~ .c", "* + p", "p + p + p", ".a + * .b", ".b ~ p > i", "p:first-child", "*:last-child", ".c:only-child",
            "i:first-of-type", "p:last-of-type", ".a:only-of-type", "*:nth-child(2n+1)", ".b:nth-child(3)", "p:nth-last-child(2)",
            "i:nth-last-of-type(2n)", ":nth-child(2 of .a)", "p:nth-last-child(1 of .b)", ":nth-child(1 of .a + .b) i",
            ":nth-child(1 of :has(i)) .c", "p:empty", ".a:empty + *", "div:empty ~ .c i", ":not(:empty) > .b", "p:first-child .c",
            "div:last-child + p", "p:nth-child(2) ~ i", ":is(.a, p):first-child > *", ":not(:first-child) > .a", ":is(.a + .b) .c",
            "div:has(.a)", "div:has(> .b)", "p:has(+ .c)", ".a:has(~ i)", "div:has(> p:first-child) .c", "p:has(i:empty)",
            ".c:has(.a + .b)", "div:has(.a) .b", ".a:has(.b) + .c", ".b:has(i) ~ p .a", "div:not(:has(p))", "p:has(+ p:last-child)",
            ".a:has(~ :nth-child(3))", "div:has(:not(.a))", "p:has(:is(.a .b))", ":has(> :nth-child(1 of .c)) > i", "#x + *", "#y .a",
            "[data-k] ~ p", "p[data-k=v] .b", "div:dir(rtl) > p", "input:disabled + i", "fieldset :enabled", ":where(.a) .b:first-child",
            "div > :nth-child(n+2)", ".c:nth-of-type(2) .a", ":has(> .a):has(> .b)", ".a:not(.b ~ .a)", "i::before",
            "p:has(:is(.a + .b .c))", ".b:has(+ :is(.a ~ .c))", "p:has(:not(.a .b))", "i:has(:is(p:first-child .b)) + .c",
            ":has(:nth-child(1 of .a .b)) > .c", "div:has(:is(.a:nth-child(2 of .b) i))", ".c:has(:is(p:empty ~ * .b))", ".a:has(:where(:last-child > .b)) .c",
            "p:has(~ :is(.a .b))", "p:has(:is(.a:not(.b ~ .c) > i))",
            ":has(> .a [data-k]) [id]:not(:has(.b))", "[data-k]:has(.b) i", "[data-k]:first-child .c", "[data-k]:empty + *", ".a [data-k]",
            "[data-k=v][id] ~ [class]", ":is([data-k], .a) > [id=x]", ":has([data-k] + .b) > [dir]", "[id]:nth-child(1 of [data-k]) i", "[DATA-K] .b",
        ];
        const TAGS: &[&str] = &["div", "p", "i", "div", "p", "fieldset", "legend", "input", "bdi"];
        struct Rng(u64);
        impl Rng {
            fn below(&mut self, n: usize) -> usize {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                (self.0 >> 11) as usize % n
            }
        }
        fn attrs(doc: &mut Document, id: NodeId, rng: &mut Rng) {
            let e = doc.get_mut(id).as_element_mut().expect("element");
            let classes: Vec<&str> = ["a", "b", "c"].into_iter().filter(|_| rng.below(3) == 0).collect();
            e.set_attr("class", &classes.join(" "));
            if rng.below(8) == 0 {
                e.set_attr("dir", ["auto", "rtl", "ltr"][rng.below(3)]);
            }
            if &*e.name.local == "fieldset" && rng.below(2) == 0 {
                e.set_attr("disabled", "");
            }
        }
        fn grow(doc: &mut Document, rng: &mut Rng, depth: usize) -> NodeId {
            let el = doc.create_html_element(TAGS[rng.below(TAGS.len())]);
            attrs(doc, el, rng);
            if depth > 0 && doc.element(el).is_some_and(|e| &*e.name.local != "input") {
                for _ in 0..rng.below(4) {
                    let child = if rng.below(4) == 0 {
                        doc.create_text(["x", "\u{5d0}", ""][rng.below(3)])
                    } else {
                        grow(doc, rng, depth - 1)
                    };
                    doc.append_child(el, child);
                }
            }
            el
        }
        // Each selector sets a property of its own kind: a value that is
        // inherited for some, so a miss shows below too.
        for s in SELECTORS {
            assert!(crate::selector_impl::parse_selector_list(s).is_some(), "{s} does not parse");
        }
        let vp = Viewport::default();
        let states = ElementStates::default();
        let mut restyled = 0;
        let mut elements = 0;
        for seed in 1..=240u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            // All the selectors in some rounds, a few in others: many at
            // once would cover for one another's misses.
            let mut css = String::new();
            for (i, s) in SELECTORS.iter().enumerate() {
                if seed % 4 == 0 || rng.below(8) == 0 {
                    css += &format!("{s} {{ --v{i}: {i}; {}: {}px }} ", ["margin-top", "letter-spacing", "padding-left"][i % 3], i + 1);
                }
            }
            let mut stylist = Stylist::new();
            stylist.add_sheet(ua_stylesheet());
            stylist.add_sheet(Arc::new(Stylesheet::parse(&css, Origin::Author)));
            let deps = stylist.interaction_deps();
            let mut doc = parse_html(b"<body></body>");
            let body = doc.body().expect("body");
            for _ in 0..4 {
                let n = grow(&mut doc, &mut rng, 3);
                doc.append_child(body, n);
            }
            let mut styles = compute_styles(&doc, &stylist, &vp);
            for round in 0..25 {
                let mut changes: Vec<FeatureChange> = Vec::new();
                let mut trees: Vec<TreeChange> = Vec::new();
                let mut log = String::new();
                for _ in 0..1 + rng.below(4) {
                    let live: Vec<NodeId> = doc.descendants(body).filter(|&n| doc.element(n).is_some()).collect();
                    let pick = |rng: &mut Rng| if live.is_empty() { body } else { live[rng.below(live.len())] };
                    let target = pick(&mut rng);
                    let op = rng.below(10);
                    log += &format!("{op} ");
                    match op {
                        // Insert a new subtree, at any place.
                        0 | 1 => {
                            let n = grow(&mut doc, &mut rng, 2);
                            let parent = if rng.below(4) == 0 { body } else { target };
                            match doc.children(parent).nth(rng.below(4)) {
                                Some(before) => doc.insert_before(before, n),
                                None => doc.append_child(parent, n),
                            }
                            trees.push(TreeChange { parent, inserted: vec![n], removed: vec![] });
                        }
                        // Remove.
                        2 | 3 if target != body => {
                            let parent = doc.parent(target).expect("parent");
                            let gap = sibling_gap(&doc, target).expect("gap");
                            doc.detach(target);
                            trees.push(TreeChange { parent, inserted: vec![], removed: vec![gap] });
                        }
                        // Move, perhaps within its parent.
                        4 if target != body => {
                            let to = if rng.below(2) == 0 { doc.parent(target).expect("parent") } else { pick(&mut rng) };
                            if to == target || doc.ancestors(to).any(|a| a == target) {
                                continue;
                            }
                            let from = doc.parent(target).expect("parent");
                            let gap = sibling_gap(&doc, target).expect("gap");
                            doc.detach(target);
                            match doc.children(to).nth(rng.below(4)) {
                                Some(before) => doc.insert_before(before, target),
                                None => doc.append_child(to, target),
                            }
                            trees.push(TreeChange { parent: from, inserted: vec![], removed: vec![gap] });
                            trees.push(TreeChange { parent: to, inserted: vec![target], removed: vec![] });
                        }
                        // Replace every child.
                        5 => {
                            for c in doc.children(target).collect::<Vec<_>>() {
                                doc.detach(c);
                            }
                            let mut inserted = Vec::new();
                            for _ in 0..rng.below(3) {
                                let n = if rng.below(2) == 0 { doc.create_text("t") } else { grow(&mut doc, &mut rng, 1) };
                                doc.append_child(target, n);
                                inserted.push(n);
                            }
                            trees.push(TreeChange { parent: target, inserted, removed: vec![SiblingGap::default()] });
                        }
                        // Text: put in, or changed where it is.
                        6 => {
                            let text = ["", "y", "\u{5d0}"][rng.below(3)];
                            let old = doc.children(target).find(|&c| doc.get(c).as_text().is_some());
                            match old {
                                Some(n) => {
                                    if let browser_dom::NodeKind::Text(t) = &mut doc.get_mut(n).kind {
                                        *t = text.into();
                                    }
                                    trees.push(TreeChange { parent: target, inserted: vec![], removed: vec![] });
                                }
                                None => {
                                    let n = doc.create_text(text);
                                    doc.append_child(target, n);
                                    trees.push(TreeChange { parent: target, inserted: vec![n], removed: vec![] });
                                }
                            }
                        }
                        // An attribute.
                        _ => {
                            let name = ["class", "class", "class", "id", "data-k", "disabled", "dir"][rng.below(7)];
                            let value = match name {
                                "class" => ["a", "b", "c", "a b", "", "b c"][rng.below(6)],
                                "id" => ["x", "y", "z"][rng.below(3)],
                                "dir" => ["rtl", "auto", "ltr"][rng.below(3)],
                                _ => "v",
                            };
                            let e = doc.get_mut(target).as_element_mut().expect("element");
                            let old = e.attr(name).unwrap_or("").to_owned();
                            if rng.below(3) == 0 { e.remove_attr(name) } else { e.set_attr(name, value) }
                            let new = doc.element(target).and_then(|e| e.attr(name)).unwrap_or("").to_owned();
                            let mut features = vec![Feature::Attr(name.to_owned())];
                            for v in [&old, &new] {
                                match name {
                                    "class" => features.extend(v.split_ascii_whitespace().map(|c| Feature::Class(c.to_owned()))),
                                    "id" => features.push(Feature::Id(v.clone())),
                                    _ => {}
                                }
                            }
                            changes.push(FeatureChange { element: target, features });
                        }
                    }
                }
                // As the change log hands them over: one entry a parent.
                let mut merged: Vec<TreeChange> = Vec::new();
                for t in trees {
                    match merged.iter_mut().find(|m| m.parent == t.parent) {
                        Some(m) => {
                            m.inserted.extend(t.inserted);
                            m.removed.extend(t.removed);
                        }
                        None => merged.push(t),
                    }
                }
                let before = styles.clone();
                let r = restyle_mutations(&doc, &stylist, &vp, &states, &mut styles, &deps, &changes, &merged);
                let full = compute_styles(&doc, &stylist, &vp);
                // All the selectors at once leave little on so small a page
                // untouched: what a change costs shows with a few.
                if seed % 4 != 0 {
                    restyled += r.styled;
                    elements += full.len();
                }
                for (id, s) in full.iter() {
                    let mine = styles.get(id);
                    let wrong: Vec<&str> = SELECTORS
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| {
                            let key = format!("--v{i}");
                            mine.map(|m| format!("{:?}", m.custom.0.get(key.as_str()))) != Some(format!("{:?}", s.custom.0.get(key.as_str())))
                        })
                        .map(|(_, s)| *s)
                        .collect();
                    assert!(
                        mine.is_some_and(|m| **m == **s),
                        "seed {seed} round {round} ops {log}: {:?} differs from a full restyle; selectors {wrong:?}\n{css}",
                        doc.element(id).map(|e| (&*e.name.local, e.attr("class"))),
                    );
                    // What changed is told, for the boxes and the paint.
                    if before.get(id).is_none_or(|b| **b != **s) {
                        assert!(r.repaint && r.changed.contains(&id), "seed {seed} round {round}: a change not reported");
                        assert!(r.moved || before.get(id).is_some_and(|b| !b.layout_differs(s)), "seed {seed} round {round}: a move not reported");
                    }
                }
                let mut seen = r.changed.clone();
                seen.sort();
                seen.dedup();
                assert_eq!(seen.len(), r.changed.len(), "seed {seed} round {round}: an element restyled twice");
            }
        }
        assert!(restyled * 2 < elements, "{restyled} of {elements} recomputed: hardly incremental");
    }

    /// Controls in the first legend of a disabled fieldset stay enabled:
    /// taking that legend out, or putting one before it, changes which.
    #[test]
    fn a_disabled_fieldset_gaining_or_losing_its_first_legend_restyles_the_controls() {
        let mut doc = parse_html(b"<fieldset id=f disabled><legend id=l1><input id=a></legend><legend id=l2><input id=b></legend></fieldset>");
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse("input { color: green } input:disabled { color: red }", Origin::Author)));
        let vp = Viewport::default();
        let states = ElementStates::default();
        let deps = stylist.interaction_deps();
        let by_id = |doc: &Document, id: &str| doc.descendants(doc.root()).find(|&n| doc.element(n).is_some_and(|e| e.id() == Some(id))).expect(id);
        let (f, l1, l2, b) = (by_id(&doc, "f"), by_id(&doc, "l1"), by_id(&doc, "l2"), by_id(&doc, "b"));
        let mut styles = compute_styles(&doc, &stylist, &vp);
        let disabled = styles[b].color;
        let mut step = |doc: &Document, t: TreeChange| {
            restyle_mutations(doc, &stylist, &vp, &states, &mut styles, &deps, &[], &[t]);
            for (id, s) in compute_styles(doc, &stylist, &vp).iter() {
                assert_eq!(**s, *styles[id]);
            }
            styles[b].color
        };
        let gap = sibling_gap(&doc, l1).expect("gap");
        doc.detach(l1);
        assert_ne!(step(&doc, TreeChange { parent: f, inserted: vec![], removed: vec![gap] }), disabled, "b is in the first legend now");
        doc.insert_before(l2, l1);
        assert_eq!(step(&doc, TreeChange { parent: f, inserted: vec![l1], removed: vec![] }), disabled, "and no longer");
    }
    /// A rule whose compounds name only attributes (YouTube has this one)
    /// restyles the elements with those, not the page, when something its
    /// `:has()` looks at changes.
    #[test]
    fn attribute_only_compounds_restyle_only_elements_with_the_attribute() {
        let rows: String = (0..500).map(|i| format!("<p><b>{i}</b></p>")).collect();
        let mut doc = parse_html(
            format!("<div id=d dialog>box</div><div id=h><div id=r role=dialog aria-hidden=true data-wide><div><i class=m></i></div></div><u dialog></u>{rows}</div>").as_bytes(),
        );
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse(
            ":has(> [role=\"dialog\"]:not([aria-hidden=\"true\"]) .m) [dialog]:not(:has(.m)) { color: red } \
             [data-wide] + u { width: 30px }",
            Origin::Author,
        )));
        let vp = Viewport::default();
        let deps = stylist.interaction_deps();
        let r = doc.descendants(doc.root()).find(|&n| doc.element(n).is_some_and(|e| e.id() == Some("r"))).expect("r");
        let u = find(&doc, "u");
        let mut styles = compute_styles(&doc, &stylist, &vp);
        let before = styles[u].color;
        doc.get_mut(r).as_element_mut().expect("r").set_attr("aria-hidden", "false");
        let change = FeatureChange { element: r, features: vec![Feature::Attr("aria-hidden".to_owned())] };
        let result = restyle_mutations(&doc, &stylist, &vp, &NO_STATES, &mut styles, &deps, &[change], &[]);
        assert!(result.styled <= 4, "{} elements restyled", result.styled);
        assert_ne!(styles[u].color, before, "the rule matches now");
        // An element that just lost the attribute had it a moment ago.
        doc.get_mut(r).as_element_mut().expect("r").remove_attr("data-wide");
        let change = FeatureChange { element: r, features: vec![Feature::Attr("data-wide".to_owned())] };
        let result = restyle_mutations(&doc, &stylist, &vp, &NO_STATES, &mut styles, &deps, &[change], &[]);
        assert!(result.moved && result.styled <= 4, "{} elements restyled", result.styled);
        for (id, s) in compute_styles(&doc, &stylist, &vp).iter() {
            assert_eq!(**s, *styles[id]);
        }
    }

    /// `rem` lengths follow the root's font size wherever they are, also
    /// below elements whose own style stays the same; another change of
    /// the root's style recomputes nothing for that.
    #[test]
    fn a_new_root_font_size_restyles_every_rem_length() {
        let mut doc = parse_html(b"<html><body><div><section><p>x</p></section></div></body></html>");
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse(
            "html { font-size: 10px } html.big { font-size: 20px } html:hover { font-size: 30px } html.wide { padding-left: 1px } \
             body { font-size: 16px } p { width: 10rem; text-indent: 1px } p::before { content: 'a'; padding-left: 2rem }",
            Origin::Author,
        )));
        let vp = Viewport::default();
        let mut states = ElementStates::default();
        let deps = stylist.interaction_deps();
        let (html, p) = (find(&doc, "html"), find(&doc, "p"));
        let mut styles = compute_styles(&doc, &stylist, &vp);
        let check = |doc: &Document, states: &ElementStates, styles: &StyleMap| {
            for (id, s) in compute_styles_with(doc, &stylist, &vp, states).iter() {
                assert_eq!(**s, *styles[id], "{:?}", doc.element(id).map(|e| &*e.name.local));
            }
        };
        let set_class = |doc: &mut Document, styles: &mut StyleMap, class: &str| {
            let old = doc.element(html).and_then(|e| e.attr("class")).unwrap_or("").to_owned();
            doc.get_mut(html).as_element_mut().expect("html").set_attr("class", class);
            let features = vec![Feature::Attr("class".to_owned()), Feature::Class(old), Feature::Class(class.to_owned())];
            restyle_mutations(doc, &stylist, &vp, &NO_STATES, styles, &deps, &[FeatureChange { element: html, features }], &[])
        };
        let before = styles[p].clone();
        let r = set_class(&mut doc, &mut styles, "big");
        assert!(r.moved && *before != *styles[p], "10rem is twice as wide");
        check(&doc, &NO_STATES, &styles);
        set_class(&mut doc, &mut styles, "");
        check(&doc, &NO_STATES, &styles);
        let r = set_class(&mut doc, &mut styles, "wide");
        assert!(r.styled < compute_styles(&doc, &stylist, &vp).len(), "no font size changed: {} restyled", r.styled);
        check(&doc, &NO_STATES, &styles);
        // By a state too.
        let changed = states.set_chain(&doc, Some(html), ElementStates::HOVER);
        restyle(&doc, &stylist, &vp, &states, &mut styles, StateChange { changed: &changed, state: StateKind::Hover, deps: &deps });
        check(&doc, &states, &styles);
    }

    /// One line added to a large page restyles that line and what can
    /// notice it, not the page, whatever position selectors are about.
    #[test]
    fn a_change_in_a_large_page_restyles_few_elements() {
        let rows: String = (0..1000).map(|i| format!("<div class=r><b>{i}</b><i></i></div>")).collect();
        let mut doc = parse_html(format!("<div id=page><div id=list>{rows}</div><div id=slot><p>first</p></div></div>").as_bytes());
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        stylist.add_sheet(Arc::new(Stylesheet::parse(
            "*:empty { min-width: 1px } .r > * + * { margin-top: 1px } *:first-child { min-height: 1px } *:last-child { color: red } \
             #page:has(.never) * { color: blue }",
            Origin::Author,
        )));
        let vp = Viewport::default();
        let states = ElementStates::default();
        let deps = stylist.interaction_deps();
        let mut styles = compute_styles(&doc, &stylist, &vp);
        let by_id = |doc: &Document, id: &str| doc.descendants(doc.root()).find(|&n| doc.element(n).is_some_and(|e| e.id() == Some(id))).expect(id);
        let mut step = |doc: &Document, t: TreeChange, most: usize| {
            let r = restyle_mutations(doc, &stylist, &vp, &states, &mut styles, &deps, &[], &[t]);
            for (id, s) in compute_styles(doc, &stylist, &vp).iter() {
                assert_eq!(**s, *styles[id]);
            }
            assert!(r.styled <= most, "recomputed {} elements", r.styled);
        };
        for parent in ["slot", "page", "list"] {
            let parent = by_id(&doc, parent);
            let n = doc.create_html_element("p");
            doc.append_child(parent, n);
            // The new one, the last child before it, and what inherits
            // from that (a row's two).
            let most = if doc.element(parent).and_then(|e| e.id()) == Some("page") { 4 } else { 5 };
            step(&doc, TreeChange { parent, inserted: vec![n], removed: vec![] }, most);
            let gap = sibling_gap(&doc, n).expect("gap");
            doc.detach(n);
            // A removal may have taken the `:has()`'s element along: its
            // rule is asked again only for the page's own subtree.
            let r = restyle_mutations(&doc, &stylist, &vp, &states, &mut compute_styles(&doc, &stylist, &vp), &InteractionDeps { has: vec![], ..deps.clone() }, &[], &[TreeChange {
                parent,
                inserted: vec![],
                removed: vec![gap],
            }]);
            assert!(r.styled <= 4, "recomputed {} elements", r.styled);
            step(&doc, TreeChange { parent, inserted: vec![], removed: vec![gap] }, usize::MAX);
        }
        // A text change is no sibling's business.
        let slot = by_id(&doc, "slot");
        step(&doc, TreeChange { parent: slot, inserted: vec![], removed: vec![] }, 0);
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
