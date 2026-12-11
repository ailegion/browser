//! Documents other than the page's own: the ones scripts make with
//! `document.implementation`, `DOMParser` and `new Document()` (DOM §4.5,
//! HTML §8.5). They have no browsing context: nothing in them is styled,
//! laid out, fetched or run.
//!
//! Such a document is a `NodeKind::Document` node in the page document's
//! arena that is not its root, so every node keeps one id space and moving
//! a node between documents is an ordinary insertion. Which document a
//! node belongs to (DOM's "node document") is kept beside the tree, only
//! for the nodes whose document is not the page's.

use url::Url;

use crate::{Document, LocalName, Node, NodeId, NodeKind, QuirksMode, local_name, ns};

/// What a document other than the page's is (DOM §4.5: its type, content
/// type, URL and mode).
#[derive(Debug, Clone)]
pub struct OtherDocument {
    /// An HTML document (`createElement` lower-cases and makes HTML
    /// elements, `tagName` is upper-case); an XML document otherwise.
    pub html: bool,
    pub content_type: String,
    /// The document's URL; `None` is `about:blank`.
    pub url: Option<Url>,
    pub quirks_mode: QuirksMode,
}

/// A `NodeIterator`'s position (DOM §6.1): kept here so a removal can
/// move it (the "pre-removing steps").
#[derive(Debug, Clone)]
pub struct NodeIteratorState {
    pub root: NodeId,
    pub reference: NodeId,
    pub before: bool,
}

/// A live range's boundary points (DOM §5.5): kept here so insertions
/// and removals move them.
#[derive(Debug, Clone)]
pub struct RangeState {
    pub start: (NodeId, u32),
    pub end: (NodeId, u32),
    live: bool,
}

impl Document {
    /// A new live range collapsed at (`node`, 0); its number.
    pub fn new_range(&mut self, node: NodeId) -> usize {
        let state = RangeState { start: (node, 0), end: (node, 0), live: true };
        match self.ranges.iter().position(|r| !r.live) {
            Some(free) => {
                self.ranges[free] = state;
                free
            }
            None => {
                self.ranges.push(state);
                self.ranges.len() - 1
            }
        }
    }

    pub fn range(&self, index: usize) -> Option<&RangeState> {
        self.ranges.get(index).filter(|r| r.live)
    }

    pub fn set_range(&mut self, index: usize, start: (NodeId, u32), end: (NodeId, u32)) {
        if let Some(r) = self.ranges.get_mut(index).filter(|r| r.live) {
            r.start = start;
            r.end = end;
        }
    }

    /// The range object is gone.
    pub fn free_range(&mut self, index: usize) {
        if let Some(r) = self.ranges.get_mut(index) {
            r.live = false;
        }
        while self.ranges.last().is_some_and(|r| !r.live) {
            self.ranges.pop();
        }
    }

    fn child_index(&self, parent: NodeId, child: NodeId) -> u32 {
        self.children(parent).position(|c| c == child).unwrap_or(0) as u32
    }

    /// `child` was linked under `parent`: boundary points in `parent`
    /// after its place move on by one (DOM's "insert", step 6).
    pub(crate) fn ranges_inserted(&mut self, parent: NodeId, child: NodeId) {
        if !self.ranges.iter().any(|r| r.live && (r.start.0 == parent || r.end.0 == parent)) {
            return;
        }
        let index = self.child_index(parent, child);
        for r in self.ranges.iter_mut().filter(|r| r.live) {
            if r.start.0 == parent && r.start.1 > index {
                r.start.1 += 1;
            }
            if r.end.0 == parent && r.end.1 > index {
                r.end.1 += 1;
            }
        }
    }

    /// `node` is about to leave `parent`: boundary points inside it move
    /// to its place, and those in `parent` after it move back by one
    /// (DOM's "remove", steps 4 to 7).
    pub(crate) fn ranges_pre_remove(&mut self, node: NodeId, parent: NodeId) {
        if !self.ranges.iter().any(|r| r.live) {
            return;
        }
        let index = self.child_index(parent, node);
        let inside = |doc: &Self, n: NodeId| n == node || doc.ancestors(n).any(|a| a == node);
        for i in 0..self.ranges.len() {
            if !self.ranges[i].live {
                continue;
            }
            let (start, end) = (self.ranges[i].start, self.ranges[i].end);
            let (start_ok, end_ok) = (self.nodes.contains_key(start.0), self.nodes.contains_key(end.0));
            if start_ok && inside(self, start.0) {
                self.ranges[i].start = (parent, index);
            } else if start.0 == parent && start.1 > index {
                self.ranges[i].start.1 -= 1;
            }
            if end_ok && inside(self, end.0) {
                self.ranges[i].end = (parent, index);
            } else if end.0 == parent && end.1 > index {
                self.ranges[i].end.1 -= 1;
            }
        }
    }

    /// The next `ranges_data_replaced` is a "replace data" of `count`
    /// code units at `offset` (`insertData`, `deleteData`, ...), not of
    /// the whole data.
    pub fn note_data_splice(&mut self, offset: u32, count: u32) {
        self.data_splice = Some((offset, count));
    }

    /// The data of `node` went from `old` to `new` UTF-16 code units
    /// (DOM's "replace data", steps 8 to 11): a boundary point inside the
    /// replaced part moves to its start, one after it moves by the
    /// difference. The whole data is the replaced part unless
    /// `note_data_splice` said otherwise.
    pub fn ranges_data_replaced(&mut self, node: NodeId, old: u32, new: u32) {
        let (offset, count) = self.data_splice.take().unwrap_or((0, old));
        let count = count.min(old.saturating_sub(offset));
        let added = new.saturating_sub(old - count);
        let moved = |at: &mut u32| {
            if *at > offset && *at <= offset + count {
                *at = offset;
            } else if *at > offset + count {
                *at = *at + added - count;
            }
        };
        for r in self.ranges.iter_mut().filter(|r| r.live) {
            if r.start.0 == node {
                moved(&mut r.start.1);
            }
            if r.end.0 == node {
                moved(&mut r.end.1);
            }
        }
    }

    /// A new `NodeIterator` position at `root`; its number.
    pub fn new_node_iterator(&mut self, root: NodeId) -> usize {
        self.node_iterators.push(NodeIteratorState { root, reference: root, before: true });
        self.node_iterators.len() - 1
    }

    pub fn node_iterator(&self, index: usize) -> Option<&NodeIteratorState> {
        self.node_iterators.get(index)
    }

    pub fn set_node_iterator(&mut self, index: usize, reference: NodeId, before: bool) {
        if let Some(state) = self.node_iterators.get_mut(index) {
            state.reference = reference;
            state.before = before;
        }
    }

    /// `removed` is about to leave its parent: each `NodeIterator` whose
    /// reference is in it moves (DOM §6.1, "NodeIterator pre-removing
    /// steps").
    pub(crate) fn node_iterators_pre_remove(&mut self, removed: NodeId) {
        if self.node_iterators.is_empty() {
            return;
        }
        for index in 0..self.node_iterators.len() {
            let NodeIteratorState { root, reference, before } = self.node_iterators[index].clone();
            if !self.nodes.contains_key(root) || !self.nodes.contains_key(reference) || removed == root {
                continue;
            }
            if !(reference == removed || self.ancestors(reference).any(|a| a == removed)) {
                continue;
            }
            if before {
                // The first node after `removed` and outside it, in `root`.
                let mut next = None;
                let mut at = removed;
                while at != root {
                    if let Some(s) = self.nodes[at].next_sibling {
                        next = Some(s);
                        break;
                    }
                    match self.nodes[at].parent {
                        Some(p) => at = p,
                        None => break,
                    }
                }
                let inside = next.is_some_and(|n| self.ancestors(n).any(|a| a == root));
                if let (Some(next), true) = (next, inside) {
                    self.node_iterators[index].reference = next;
                    continue;
                }
                self.node_iterators[index].before = false;
            }
            let target = match self.nodes[removed].prev_sibling {
                None => self.nodes[removed].parent,
                Some(mut last) => {
                    while let Some(c) = self.nodes[last].last_child {
                        last = c;
                    }
                    Some(last)
                }
            };
            if let Some(target) = target {
                self.node_iterators[index].reference = target;
            }
        }
    }

    /// A new `CDATASection` holding `data`: a text node that says it is
    /// one (`nodeType` 4; XML documents only).
    pub fn create_cdata(&mut self, data: &str) -> NodeId {
        let id = self.create_text(data);
        self.cdata.insert(id);
        id
    }

    /// Whether the text node `id` is a `CDATASection`.
    pub fn is_cdata(&self, id: NodeId) -> bool {
        !self.cdata.is_empty() && self.cdata.contains(&id)
    }

    /// A new document node with no children, of its own document.
    pub fn create_document(&mut self, meta: OtherDocument) -> NodeId {
        let id = self.nodes.insert(Node::new(NodeKind::Document));
        self.node_docs.insert(id, id);
        self.other_docs.insert(id, meta);
        id
    }

    /// What the document node `doc` is, when it is not the page's.
    pub fn other_document(&self, doc: NodeId) -> Option<&OtherDocument> {
        self.other_docs.get(&doc)
    }

    pub fn other_document_mut(&mut self, doc: NodeId) -> Option<&mut OtherDocument> {
        self.other_docs.get_mut(&doc)
    }

    /// Whether any document but the page's exists.
    pub fn has_other_documents(&self) -> bool {
        !self.other_docs.is_empty()
    }

    /// The node document of `id` (DOM §4.4): the document node itself for
    /// a document.
    pub fn node_document(&self, id: NodeId) -> NodeId {
        if self.node_docs.is_empty() {
            return self.root;
        }
        self.node_docs.get(&id).copied().filter(|d| self.nodes.contains_key(*d)).unwrap_or(self.root)
    }

    /// Whether `id`'s node document is the page's.
    pub fn in_page_document(&self, id: NodeId) -> bool {
        self.node_docs.is_empty() || self.node_document(id) == self.root
    }

    /// Whether `id`'s node document is an HTML document (DOM §4.5).
    pub fn in_html_document(&self, id: NodeId) -> bool {
        let doc = self.node_document(id);
        self.other_docs.get(&doc).is_none_or(|d| d.html)
    }

    /// The URL of `id`'s node document; `None` is `about:blank` for a
    /// document other than the page's.
    pub fn node_document_url(&self, id: NodeId) -> Option<Url> {
        match self.other_docs.get(&self.node_document(id)) {
            Some(other) => other.url.clone(),
            None => self.document_url().cloned(),
        }
    }

    /// The document base URL of `id`'s node document (HTML §2.5.1): the
    /// page's, or for another document the frozen base URL of its first
    /// `<base>` with an `href`, else its URL.
    pub fn node_base_url(&self, id: NodeId) -> Option<Url> {
        let doc = self.node_document(id);
        let Some(other) = self.other_docs.get(&doc) else { return self.base_url.clone() };
        let fallback = other.url.clone();
        let base = self.descendants(doc).find_map(|n| {
            self.nodes[n].as_element().filter(|e| e.name.ns == ns!(html) && e.name.local == local_name!("base")).and_then(|e| e.attr("href"))
        });
        let Some(href) = base else { return fallback };
        let parsed = match &fallback {
            Some(f) => f.join(href).ok(),
            None => Url::parse(href).ok(),
        };
        match parsed {
            Some(u) if !matches!(u.scheme(), "data" | "javascript") => Some(u),
            _ => fallback,
        }
    }

    /// The node document of the detached node `id` (one just created) is
    /// `doc`.
    pub fn set_node_document(&mut self, id: NodeId, doc: NodeId) {
        if doc == self.root {
            self.node_docs.remove(&id);
        } else {
            self.node_docs.insert(id, doc);
        }
    }

    /// DOM's "adopt" (§4.5), the part after the removal: the node document
    /// of `id`, its descendants and the contents of the templates among
    /// them becomes `doc`. An `<img>` whose document changed updates its
    /// image data (HTML §4.8.3, the adopting steps).
    pub fn adopt_subtree(&mut self, id: NodeId, doc: NodeId) {
        if self.node_docs.is_empty() && doc == self.root {
            return;
        }
        let mut stack = vec![id];
        while let Some(n) = stack.pop() {
            if matches!(self.nodes[n].kind, NodeKind::Document) {
                continue;
            }
            let before = self.node_document(n);
            if before != doc {
                self.set_node_document(n, doc);
                if self.is_html_img(n) {
                    self.image_mutations.push(n);
                }
                // A media element that came into the page's document
                // selects its resource there.
                if doc == self.root && self.is_html_media(n) {
                    self.media_notes.push((n, crate::MEDIA_NOTE_ADOPTED));
                }
            }
            if let Some(contents) = self.nodes[n].as_element().and_then(|e| e.template_contents) {
                stack.push(contents);
            }
            let mut child = self.nodes[n].first_child;
            while let Some(c) = child {
                child = self.nodes[c].next_sibling;
                stack.push(c);
            }
        }
    }

    /// `child` was placed under `parent`: it is adopted into the parent's
    /// node document (DOM's "insert", step 7.1).
    pub(crate) fn adopt_on_insert(&mut self, child: NodeId, parent: NodeId) {
        if self.node_docs.is_empty() {
            return;
        }
        let doc = self.node_document(parent);
        self.adopt_subtree(child, doc);
    }

    /// A node was freed.
    pub(crate) fn forget_node_document(&mut self, id: NodeId) {
        if !self.node_docs.is_empty() {
            self.node_docs.remove(&id);
            self.other_docs.remove(&id);
        }
        if !self.cdata.is_empty() {
            self.cdata.remove(&id);
        }
    }

    /// The document element of the document node `doc`.
    pub fn document_element_of(&self, doc: NodeId) -> Option<NodeId> {
        self.children(doc).find(|&c| self.nodes[c].is_element())
    }

    fn html_child_of_root(&self, doc: NodeId, name: &LocalName) -> Option<NodeId> {
        let root = self.document_element_of(doc)?;
        let is_html = self.nodes[root].as_element().is_some_and(|e| e.name.ns == ns!(html) && e.name.local == local_name!("html"));
        if !is_html {
            return None;
        }
        self.find_child_element(root, name)
    }

    /// `head` of the document node `doc` (HTML §3.1.5).
    pub fn head_of(&self, doc: NodeId) -> Option<NodeId> {
        self.html_child_of_root(doc, &local_name!("head"))
    }

    /// `body` of the document node `doc`: the first `body` or `frameset`
    /// child of the `html` element.
    pub fn body_of(&self, doc: NodeId) -> Option<NodeId> {
        let root = self.document_element_of(doc)?;
        let is = |id: NodeId, local: LocalName| self.nodes[id].as_element().is_some_and(|e| e.name.ns == ns!(html) && e.name.local == local);
        if !is(root, local_name!("html")) {
            return None;
        }
        self.children(root).find(|&c| is(c, local_name!("body")) || is(c, local_name!("frameset")))
    }

    /// The doctype child of the document node `doc`.
    pub fn doctype_of(&self, doc: NodeId) -> Option<NodeId> {
        self.children(doc).find(|&c| matches!(self.nodes[c].kind, NodeKind::Doctype { .. }))
    }

    /// Move the whole tree of `other` (a document parsed on its own) into
    /// this arena as a document of its own, described by `meta`. Only the
    /// tree is taken: node kinds, attributes and template contents.
    pub fn import_document(&mut self, other: &Document, meta: OtherDocument) -> NodeId {
        let doc = self.create_document(meta);
        let children: Vec<NodeId> = other.children(other.root()).collect();
        for c in children {
            let copy = self.copy_from(other, c, doc);
            self.append_child(doc, copy);
        }
        doc
    }

    /// Parse `text` as XML into a new document described by `meta`. Text
    /// that is not well-formed gives a document whose root is a
    /// `parsererror` element holding the message (DOM Parsing §2, the
    /// element as Firefox names it).
    pub fn parse_xml(&mut self, text: &str, meta: OtherDocument) -> NodeId {
        let doc = self.create_document(meta);
        let options = roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        };
        match roxmltree::Document::parse_with_options(text, options) {
            Ok(tree) => {
                for child in tree.root().children() {
                    if let Some(copy) = self.copy_xml(child, doc, &[]) {
                        self.append_child(doc, copy);
                    }
                }
            }
            Err(error) => {
                const NS: &str = "http://www.mozilla.org/newlayout/xml/parsererror.xml";
                let root = self.create_element_ns(NS, "parsererror");
                self.set_node_document(root, doc);
                let message = self.create_text(format!("XML Parsing Error: {error}"));
                self.append_child(root, message);
                let source = self.create_element_ns(NS, "sourcetext");
                self.append_child(root, source);
                self.append_child(doc, root);
            }
        }
        doc
    }

    /// One node of a parsed XML tree as a node here; `inherited` is the
    /// namespace declarations in scope on its parent.
    fn copy_xml(&mut self, node: roxmltree::Node<'_, '_>, doc: NodeId, inherited: &[(Option<String>, String)]) -> Option<NodeId> {
        use html5ever::{Attribute, Namespace, Prefix, QualName};
        let id = match node.node_type() {
            roxmltree::NodeType::Root => return None,
            roxmltree::NodeType::Text => self.create_text(node.text().unwrap_or("")),
            roxmltree::NodeType::Comment => self.create_node(NodeKind::Comment(node.text().unwrap_or("").to_owned())),
            roxmltree::NodeType::PI => {
                let pi = node.pi()?;
                self.create_node(NodeKind::ProcessingInstruction {
                    target: pi.target.to_owned(),
                    data: pi.value.unwrap_or("").to_owned(),
                })
            }
            roxmltree::NodeType::Element => {
                let scope: Vec<(Option<String>, String)> = node.namespaces().map(|n| (n.name().map(str::to_owned), n.uri().to_owned())).collect();
                let tag = node.tag_name();
                let ns = tag.namespace().unwrap_or("");
                let prefix = scope.iter().find(|(p, uri)| uri == ns && p.is_some() && !ns.is_empty()).and_then(|(p, _)| p.clone());
                // The default namespace wins when it is the element's.
                let default_is_ns = scope.iter().any(|(p, uri)| p.is_none() && uri == ns);
                let prefix = if default_is_ns { None } else { prefix };
                let name = QualName::new(prefix.map(Prefix::from), Namespace::from(ns), LocalName::from(tag.name()));
                let mut attrs: Vec<Attribute> = Vec::new();
                // The declarations made on this element are attributes in
                // the XMLNS namespace.
                for (p, uri) in &scope {
                    if inherited.contains(&(p.clone(), uri.clone())) || p.as_deref() == Some("xml") {
                        continue;
                    }
                    let name = match p {
                        Some(p) => QualName::new(Some(Prefix::from("xmlns")), ns!(xmlns), LocalName::from(p.as_str())),
                        None => QualName::new(None, ns!(xmlns), local_name!("xmlns")),
                    };
                    attrs.push(Attribute { name, value: uri.as_str().into() });
                }
                for a in node.attributes() {
                    let ans = a.namespace().unwrap_or("");
                    let prefix = if ans.is_empty() {
                        None
                    } else if ans == "http://www.w3.org/XML/1998/namespace" {
                        Some("xml".to_owned())
                    } else {
                        scope.iter().find(|(p, uri)| uri == ans && p.is_some()).and_then(|(p, _)| p.clone())
                    };
                    attrs.push(Attribute {
                        name: QualName::new(prefix.map(Prefix::from), Namespace::from(ans), LocalName::from(a.name())),
                        value: a.value().into(),
                    });
                }
                let id = self.create_element(name, attrs);
                self.set_node_document(id, doc);
                for child in node.children() {
                    if let Some(copy) = self.copy_xml(child, doc, &scope) {
                        self.append_child(id, copy);
                    }
                }
                id
            }
        };
        self.set_node_document(id, doc);
        Some(id)
    }

    fn copy_from(&mut self, other: &Document, id: NodeId, doc: NodeId) -> NodeId {
        let mut kind = other.get(id).kind.clone();
        if let NodeKind::Element(e) = &mut kind
            && let Some(contents) = e.template_contents
        {
            let fragment = self.create_node(NodeKind::DocumentFragment);
            self.set_node_document(fragment, doc);
            let children: Vec<NodeId> = other.children(contents).collect();
            for c in children {
                let copy = self.copy_from(other, c, doc);
                self.append_child(fragment, copy);
            }
            self.note_template_contents(fragment);
            e.template_contents = Some(fragment);
        }
        let copy = self.create_node(kind);
        self.set_node_document(copy, doc);
        let children: Vec<NodeId> = other.children(id).collect();
        for c in children {
            let child = self.copy_from(other, c, doc);
            self.append_child(copy, child);
        }
        copy
    }
}
