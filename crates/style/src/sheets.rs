//! A document's style sheets (CSSOM §6.2 "document or shadow root CSS
//! style sheets"): one slot per sheet in cascade order, kept in step with
//! the document's `<style>` and `<link rel=stylesheet>` elements. The tab
//! owns the list and lends it to the script host with the view, so a
//! script sees a sheet the moment its element is in the document, and
//! what a script changes through the CSSOM is what the cascade reads.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use browser_dom::{Document, NodeId};
use html5ever::{local_name, ns};
use url::Url;

use crate::cascade::Stylist;
use crate::media::MediaQueryList;
use crate::stylesheet::{Origin, Rule, Stylesheet};
use crate::ua::ua_stylesheet;

/// How deep `@import`s are followed.
pub const MAX_IMPORT_DEPTH: u8 = 6;

/// One style sheet, possibly still loading.
#[derive(Debug, Clone)]
pub struct SheetSlot {
    /// The sheet's identity: a new sheet (an element's text or target
    /// changed) is a new id.
    pub id: u64,
    /// The `<style>` or `<link>` element the sheet comes from; an
    /// `@import`'s slot carries its importer's, so they go together. The
    /// null id for a constructed sheet.
    pub source: NodeId,
    /// For an `@import`'s sheet: the importing sheet, and which of its
    /// imports this is.
    pub parent: Option<u64>,
    pub import_index: usize,
    /// A link's or import's target; the base URL of a `<style>`'s text or
    /// of a constructed sheet.
    pub url: Option<Url>,
    pub media: MediaQueryList,
    /// The owner element's `media` attribute the list was last read from.
    media_attr: Option<String>,
    /// Hash of a `<style>`'s text, so an edit by script is noticed.
    pub text_hash: u64,
    pub depth: u8,
    /// A `<style>`'s sheet.
    pub inline: bool,
    pub title: String,
    pub alternate: bool,
    /// The CSSOM's disabled flag.
    pub disabled: bool,
    /// The origin-clean flag: unset for a sheet fetched from another
    /// origin without CORS, whose rules a script may not read.
    pub clean: bool,
    pub sheet: Option<Arc<Stylesheet>>,
}

fn text_hash(text: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// The sheets of one document.
#[derive(Debug, Default)]
pub struct SheetList {
    /// In cascade order: each sheet after the sheets it imports.
    pub slots: Vec<SheetSlot>,
    /// External sheets already fetched and parsed, by URL, so a second
    /// element (or import) with the same target does not fetch again.
    pub loaded: HashMap<Url, Arc<Stylesheet>>,
    /// The URLs among `loaded` whose response the document may not read
    /// (another origin, no CORS).
    pub tainted: HashSet<Url>,
    /// Sheets a script constructed (`new CSSStyleSheet()`), and those of
    /// them the document adopted, in order (after every element's sheet).
    pub constructed: HashMap<u64, SheetSlot>,
    pub adopted: Vec<u64>,
    /// The preferred CSS style sheet set name (CSSOM §6.2), once a titled
    /// sheet gave one.
    pub preferred: Option<String>,
    /// Links whose `disabled` attribute was removed ("explicitly
    /// enabled", HTML §4.2.4), and links last seen with the attribute.
    enabled: HashSet<NodeId>,
    held_back: HashSet<NodeId>,
    /// Something the cascade reads changed since the owner last looked.
    pub changed: bool,
    next_id: u64,
}

enum Source {
    /// The text, and the base URL it was set under.
    Inline(String, Option<Url>),
    Link(Url),
}

impl SheetList {
    fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    pub fn slot(&self, id: u64) -> Option<&SheetSlot> {
        self.slots.iter().find(|s| s.id == id).or_else(|| self.constructed.get(&id))
    }

    pub fn slot_mut(&mut self, id: u64) -> Option<&mut SheetSlot> {
        match self.slots.iter().position(|s| s.id == id) {
            Some(i) => Some(&mut self.slots[i]),
            None => self.constructed.get_mut(&id),
        }
    }

    /// The sheet of the element `node` (`link.sheet`, `style.sheet`).
    pub fn sheet_of(&self, node: NodeId) -> Option<u64> {
        self.slots.iter().rev().find(|s| s.source == node && s.parent.is_none()).map(|s| s.id)
    }

    /// The document's sheets in tree order (`document.styleSheets`): the
    /// elements' own, not the ones they import.
    pub fn top_level(&self) -> Vec<u64> {
        self.slots.iter().filter(|s| s.parent.is_none()).map(|s| s.id).collect()
    }

    /// The sheet the `index`th import of `parent` loads.
    pub fn import_child(&self, parent: u64, index: usize) -> Option<u64> {
        self.slots.iter().find(|s| s.parent == Some(parent) && s.import_index == index).map(|s| s.id)
    }

    /// Whether the sheet is left out of the cascade: its own flag or an
    /// importer's.
    pub fn is_disabled(&self, slot: &SheetSlot) -> bool {
        if slot.disabled {
            return true;
        }
        let mut parent = slot.parent;
        while let Some(id) = parent {
            let Some(p) = self.slots.iter().find(|s| s.id == id) else { return true };
            if p.disabled {
                return true;
            }
            parent = p.parent;
        }
        false
    }

    /// A link's `disabled` attribute was removed: its sheet is made again
    /// and is no alternative sheet from here on (HTML §4.2.4 "explicitly
    /// enabled").
    pub fn note_enabled(&mut self, link: NodeId) {
        self.enabled.insert(link);
    }

    /// CSSOM "add a CSS style sheet": whether a new sheet with this title
    /// starts disabled, the preferred set taking its name from the first
    /// titled sheet that is no alternative.
    fn starts_disabled(&mut self, title: &str, alternate: bool) -> bool {
        if title.is_empty() {
            return false;
        }
        if !alternate && self.preferred.is_none() {
            self.preferred = Some(title.to_owned());
        }
        self.preferred.as_deref() != Some(title)
    }

    /// Make the slots match the document's `<style>` and `<link
    /// rel=stylesheet>` elements, in document order: a slot whose element
    /// is unchanged is kept (with its imports, a fetch in flight and what
    /// a script did to it), a new or changed element gets a new slot (an
    /// inline sheet is parsed, an external one filled if its URL is
    /// loaded, else left for the owner to fetch: `unloaded`), and the
    /// slots of a removed element go. Whether anything changed.
    pub fn sync(&mut self, doc: &Document) -> bool {
        struct Found {
            node: NodeId,
            media: Option<String>,
            title: String,
            alternate: bool,
            source: Source,
        }
        let mut found: Vec<Found> = Vec::new();
        let mut held_back = HashSet::new();
        for id in doc.descendants(doc.root()) {
            let Some(e) = doc.element(id) else { continue };
            if e.name.ns != ns!(html) {
                continue;
            }
            let media = e.attr("media").map(str::to_owned);
            let title = e.attr("title").unwrap_or("").to_owned();
            if e.name.local == local_name!("style") {
                // HTML §4.2.6 "update a style block": a `type` that is
                // neither empty nor `text/css` makes no sheet.
                if e.attr("type").is_some_and(|t| !t.is_empty() && !t.eq_ignore_ascii_case("text/css")) {
                    continue;
                }
                found.push(Found {
                    node: id,
                    media,
                    title,
                    alternate: false,
                    source: Source::Inline(doc.text_content(id), doc.sheet_base(id).cloned()),
                });
            } else if e.name.local == local_name!("link") {
                let rel = e.attr("rel").unwrap_or("");
                let is_sheet = rel.split_ascii_whitespace().any(|r| r.eq_ignore_ascii_case("stylesheet"));
                if !is_sheet {
                    continue;
                }
                // HTML §4.2.4: a disabled link has no sheet.
                if e.attr("disabled").is_some() {
                    held_back.insert(id);
                    continue;
                }
                if self.held_back.contains(&id) {
                    self.enabled.insert(id);
                }
                // A `type` naming another language is not fetched.
                let css = e.attr("type").is_none_or(|t| {
                    let essence = t.split(';').next().unwrap_or("").trim();
                    essence.is_empty() || essence.eq_ignore_ascii_case("text/css")
                });
                if !css {
                    continue;
                }
                // An alternative style sheet: `alternate` with a title,
                // unless the link was explicitly enabled.
                let alternate = rel.split_ascii_whitespace().any(|r| r.eq_ignore_ascii_case("alternate"))
                    && !title.is_empty()
                    && !self.enabled.contains(&id);
                if let Some(href) = e.attr("href")
                    && !href.is_empty()
                    && let Some(url) = doc.link_url(id, href)
                {
                    found.push(Found {
                        node: id,
                        media,
                        title,
                        alternate,
                        source: Source::Link(url),
                    });
                }
            }
        }
        self.held_back = held_back;
        let mut by_source: HashMap<NodeId, Vec<SheetSlot>> = HashMap::new();
        for slot in std::mem::take(&mut self.slots) {
            by_source.entry(slot.source).or_default().push(slot);
        }
        let mut changed = false;
        for f in found {
            // The element's own slot is the last of its group; its
            // imports come before it.
            let mut same = by_source.remove(&f.node).unwrap_or_default();
            let unchanged = same.last().is_some_and(|main| {
                main.alternate == f.alternate
                    && match &f.source {
                        Source::Inline(css, base) => main.inline && main.url == *base && main.text_hash == text_hash(css),
                        Source::Link(url) => !main.inline && main.url.as_ref() == Some(url),
                    }
            });
            if unchanged {
                // The `media` attribute is read where it stands: a change
                // to it changes the sheet's media, not the sheet.
                if let Some(main) = same.last_mut() {
                    if main.media_attr != f.media {
                        main.media = f.media.as_deref().map_or_else(MediaQueryList::all, MediaQueryList::parse_str);
                        main.media_attr = f.media;
                        changed = true;
                    }
                    main.title = f.title;
                }
                self.slots.append(&mut same);
                continue;
            }
            changed = true;
            let disabled = self.starts_disabled(&f.title, f.alternate);
            let id = self.new_id();
            let index = self.slots.len();
            let mut slot = SheetSlot {
                id,
                source: f.node,
                parent: None,
                import_index: 0,
                url: None,
                media: f.media.as_deref().map_or_else(MediaQueryList::all, MediaQueryList::parse_str),
                media_attr: f.media,
                text_hash: 0,
                depth: 0,
                inline: false,
                title: f.title,
                alternate: f.alternate,
                disabled,
                clean: true,
                sheet: None,
            };
            match f.source {
                Source::Inline(css, base) => {
                    let sheet = Arc::new(Stylesheet::parse_with_base(&css, Origin::Author, base.as_ref()));
                    slot.url = base;
                    slot.text_hash = text_hash(&css);
                    slot.inline = true;
                    self.slots.push(slot);
                    let index = index + self.place_imports(index, &sheet, &mut Vec::new());
                    self.slots[index].sheet = Some(sheet);
                }
                Source::Link(url) => {
                    slot.url = Some(url);
                    self.slots.push(slot);
                    self.fill_from_loaded(index);
                }
            }
        }
        // Whatever is left belonged to elements that are gone (or were
        // replaced above); a fetch still in flight for them finds no
        // empty slot with its URL and is dropped.
        if !by_source.is_empty() {
            changed = true;
        }
        self.changed |= changed;
        changed
    }

    /// Fill the slot at `index` from the loaded sheets, if its URL is
    /// among them.
    fn fill_from_loaded(&mut self, index: usize) {
        let Some(url) = self.slots[index].url.clone() else { return };
        if let Some(sheet) = self.loaded.get(&url).cloned() {
            let index = index + self.place_imports(index, &sheet, &mut Vec::new());
            self.slots[index].clean = !self.tainted.contains(&url);
            self.slots[index].sheet = Some(sheet);
        }
    }

    /// Insert the slots of `sheet`'s `@import`s before the slot at
    /// `index` (the importer), each filled when its URL is loaded. A slot
    /// in `pool` that was this importer's child for the same URL is used
    /// again, with everything under it. Returns how many slots were
    /// inserted before `index`.
    fn place_imports(&mut self, index: usize, sheet: &Stylesheet, pool: &mut Vec<SheetSlot>) -> usize {
        let (parent, source, depth) = (self.slots[index].id, self.slots[index].source, self.slots[index].depth);
        if depth >= MAX_IMPORT_DEPTH || sheet.imports.is_empty() {
            return 0;
        }
        let mut insert_at = index;
        for (import_index, (href, media)) in sheet.imports.iter().enumerate() {
            let Ok(url) = Url::parse(href) else { continue };
            let before = self.slots.len();
            if let Some(at) = pool.iter().position(|s| s.parent == Some(parent) && s.url.as_ref() == Some(&url)) {
                // The child and everything it imports, in their order.
                let mut ids = vec![pool[at].id];
                loop {
                    let more: Vec<u64> = pool
                        .iter()
                        .filter(|s| s.parent.is_some_and(|p| ids.contains(&p)) && !ids.contains(&s.id))
                        .map(|s| s.id)
                        .collect();
                    if more.is_empty() {
                        break;
                    }
                    ids.extend(more);
                }
                let mut kept = Vec::new();
                let mut i = 0;
                while i < pool.len() {
                    if ids.contains(&pool[i].id) {
                        kept.push(pool.remove(i));
                    } else {
                        i += 1;
                    }
                }
                if let Some(child) = kept.last_mut() {
                    child.media = media.clone();
                    child.import_index = import_index;
                }
                let count = kept.len();
                self.slots.splice(insert_at..insert_at, kept);
                insert_at += count;
                continue;
            }
            let id = self.new_id();
            self.slots.insert(
                insert_at,
                SheetSlot {
                    id,
                    source,
                    parent: Some(parent),
                    import_index,
                    url: Some(url),
                    media: media.clone(),
                    media_attr: None,
                    text_hash: 0,
                    depth: depth + 1,
                    inline: false,
                    title: String::new(),
                    alternate: false,
                    disabled: false,
                    clean: true,
                    sheet: None,
                },
            );
            self.fill_from_loaded(insert_at);
            // A loaded import may have inserted its own imports before it.
            insert_at += 1 + (self.slots.len() - before - 1);
        }
        insert_at - index
    }

    /// The sheets still to fetch: slot, URL, import depth.
    pub fn unloaded(&self) -> Vec<(u64, Url, u8)> {
        self.slots
            .iter()
            .filter(|s| s.sheet.is_none() && !s.inline)
            .filter_map(|s| s.url.clone().map(|u| (s.id, u, s.depth)))
            .collect()
    }

    /// The sheet at `url` arrived (`clean`: the document may read it):
    /// every slot waiting for it takes it. Imports are inserted before a
    /// slot, moving it, so each is found afresh.
    pub fn fill(&mut self, url: &Url, sheet: Arc<Stylesheet>, clean: bool) {
        self.loaded.insert(url.clone(), sheet.clone());
        if !clean {
            self.tainted.insert(url.clone());
        }
        while let Some(index) = self
            .slots
            .iter()
            .position(|s| s.url.as_ref() == Some(url) && s.sheet.is_none() && !s.inline)
        {
            let index = index + self.place_imports(index, &sheet, &mut Vec::new());
            self.slots[index].clean = clean;
            self.slots[index].sheet = Some(sheet.clone());
        }
        self.changed = true;
    }

    /// A script changed the rules of the sheet `id` (the CSSOM): the slot
    /// takes the new sheet, and the slots of its imports follow its
    /// `@import` rules as they are now (one that is still there keeps its
    /// sheet, a new one is filled or left to fetch, a removed one goes).
    pub fn set_sheet(&mut self, id: u64, sheet: Arc<Stylesheet>) {
        if let Some(slot) = self.constructed.get_mut(&id) {
            slot.sheet = Some(sheet);
            // Only an adopted one is in the cascade.
            self.changed |= self.adopted.contains(&id);
            return;
        }
        if !self.slots.iter().any(|s| s.id == id) {
            return;
        }
        self.changed = true;
        // Everything under the slot comes out, to be placed again.
        let mut under = vec![id];
        loop {
            let more: Vec<u64> = self
                .slots
                .iter()
                .filter(|s| s.parent.is_some_and(|p| under.contains(&p)) && !under.contains(&s.id))
                .map(|s| s.id)
                .collect();
            if more.is_empty() {
                break;
            }
            under.extend(more);
        }
        let mut pool = Vec::new();
        let mut i = 0;
        while i < self.slots.len() {
            if self.slots[i].id != id && under.contains(&self.slots[i].id) {
                pool.push(self.slots.remove(i));
            } else {
                i += 1;
            }
        }
        let Some(index) = self.slots.iter().position(|s| s.id == id) else { return };
        let index = index + self.place_imports(index, &sheet, &mut pool);
        self.slots[index].sheet = Some(sheet);
    }

    /// A sheet a script constructed: empty, not in the document until it
    /// is adopted.
    pub fn construct(&mut self, media: MediaQueryList, disabled: bool, base: Option<Url>) -> u64 {
        let id = self.new_id();
        self.constructed.insert(
            id,
            SheetSlot {
                id,
                source: NodeId::default(),
                parent: None,
                import_index: 0,
                url: base,
                media,
                media_attr: None,
                text_hash: 0,
                depth: 0,
                inline: false,
                title: String::new(),
                alternate: false,
                disabled,
                clean: true,
                sheet: Some(Arc::new(Stylesheet::from_rules(Vec::new(), None))),
            },
        );
        id
    }

    /// The sheets in effect, in cascade order: the UA sheet, each
    /// element's sheet after the sheets it imports, then the adopted
    /// ones. A sheet is under its own media and those of its importers.
    pub fn stylist(&self) -> Stylist {
        let mut stylist = Stylist::new();
        stylist.add_sheet(ua_stylesheet());
        let adopted = self.adopted.iter().filter_map(|id| self.constructed.get(id));
        for slot in self.slots.iter().chain(adopted) {
            let Some(sheet) = &slot.sheet else { continue };
            if self.is_disabled(slot) {
                continue;
            }
            let all = MediaQueryList::all();
            let mut medias: Vec<&MediaQueryList> = Vec::new();
            if slot.media != all {
                medias.push(&slot.media);
            }
            let mut parent = slot.parent;
            while let Some(id) = parent {
                let Some(p) = self.slots.iter().find(|s| s.id == id) else { break };
                if p.media != all {
                    medias.push(&p.media);
                }
                parent = p.parent;
            }
            if medias.is_empty() {
                stylist.add_sheet(sheet.clone());
                continue;
            }
            // A `media` attribute (an import's media) wraps the whole
            // sheet.
            let mut rules = sheet.rules.clone();
            for media in medias {
                rules = vec![Rule::Media(Box::new(media.clone()), rules)];
            }
            stylist.add_sheet(Arc::new(Stylesheet {
                origin: Origin::Author,
                rules,
                imports: Vec::new(),
                referrer: sheet.referrer.clone(),
            }));
        }
        stylist
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_follow_the_document_and_titles_pick_the_preferred_set() {
        let doc = browser_dom::parse_html(
            b"<style title=a>p{}</style><style title=b>q{}</style><style type=text/x>r{}</style>\
             <link rel=stylesheet href=http://h/x.css><link rel='alternate stylesheet' title=c href=http://h/y.css>\
             <link rel=stylesheet disabled href=http://h/z.css><style media=print>@import 'http://h/i.css';</style>",
        );
        let mut list = SheetList::default();
        assert!(list.sync(&doc));
        let top = list.top_level();
        assert_eq!(top.len(), 5, "the typed style and the disabled link have no sheet");
        let flags: Vec<bool> = top.iter().map(|id| list.slot(*id).is_some_and(|s| s.disabled)).collect();
        assert_eq!(flags, [false, true, false, true, false], "only the first titled set is on");
        assert_eq!(list.preferred.as_deref(), Some("a"));
        assert_eq!(list.unloaded().len(), 3, "two links and the import");
        let import = list.import_child(top[4], 0).expect("the import has a slot");
        assert_eq!(list.slot(import).map(|s| s.depth), Some(1));
        // Unchanged elements keep their sheets.
        assert!(!list.sync(&doc));
        assert_eq!(list.top_level(), top);
        // A loaded import is under its importer's media.
        let url = Url::parse("http://h/i.css").expect("a url");
        list.fill(&url, Arc::new(Stylesheet::parse("i { color: red }", Origin::Author)), true);
        let stylist = list.stylist();
        let last = stylist.sheets().last().expect("a sheet");
        assert!(matches!(&last.rules[..], [Rule::Media(q, _)] if q.text() == "print"));
        // The importer's rules changed: the import that is still there
        // keeps its slot, one that is gone loses it.
        let kept = Arc::new(Stylesheet::parse_with_base("@import 'http://h/i.css'; b { }", Origin::Author, None));
        list.set_sheet(top[4], kept);
        assert_eq!(list.import_child(top[4], 0), Some(import));
        list.set_sheet(top[4], Arc::new(Stylesheet::parse("b { }", Origin::Author)));
        assert_eq!(list.import_child(top[4], 0), None);
    }
}
