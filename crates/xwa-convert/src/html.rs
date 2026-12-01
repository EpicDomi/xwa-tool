//! Article content from Wikipedia HTML as mwoffliner writes it (Parsoid
//! output inside a skin wrapper).
//!
//! The walk keeps what reads well on an e-reader: text, headings, lists,
//! quotes, tables, the infobox, and links resolved to article ids. It drops
//! navigation boxes, edit chrome, citation markers, reference lists and
//! lists of external links. Section headings left empty by that are
//! removed, so "References" and "External links" disappear in any language.

use std::collections::HashMap;

use ego_tree::{NodeId, NodeRef};
use scraper::node::Element;
use scraper::{Html, Node};
use unicode_normalization::{UnicodeNormalization, is_nfc};
use xwa_format::content::{
    Anchor, Article, Block, Cell, Formula, Infobox, InfoboxRow, Inline, ListKind, Place, Sidebar,
    SidebarGroup, SidebarLink, Style, Table, Tree, TreeNode, anchor_hash, heading_anchor_hash,
    is_no_break_space, plain_text, tidy_pre,
};
use xwa_format::records::article_flags;

use crate::images::Kind;
use crate::links::resolve_href;
use crate::mathml;

/// What extraction needs from the rest of the archive.
pub trait Resolver: Sync {
    /// Article id for a decoded archive path, after redirects.
    fn article(&self, path: &str) -> Option<u32>;
    /// A key for the image at a decoded archive path, if it is stored and
    /// images are wanted.
    fn image(&self, _path: &str) -> Option<u32> {
        None
    }
    /// The anchor hash of the place a path leads to, when it is a
    /// redirect to a section of its article.
    fn anchor(&self, _path: &str) -> Option<u32> {
        None
    }
    /// A drawn formula for LaTeX source, if formulas are drawn and this one
    /// lays out.
    fn formula(&self, _tex: &str, _display: bool) -> Option<Formula> {
        None
    }
}

/// An image an article uses. The article's content refers to images by
/// their index in [`Extracted::images`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageUse {
    /// The key [`Resolver::image`] gave.
    pub key: u32,
    pub kind: Kind,
    /// The original's size on the wiki (`data-file-width`, `-height`), or
    /// zeros if the page does not say.
    pub source_size: (u32, u32),
}

/// Counts for the conversion report.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub links: u64,
    /// Internal links whose target is not in the archive (kept as text).
    pub unresolved_links: u64,
    pub formulas: u64,
    /// Formulas drawn as math; the rest are written as text.
    pub formulas_drawn: u64,
    /// Images placed in articles.
    pub images: u64,
    pub images_skipped: u64,
    pub tables: u64,
    /// Cladograms, kept as trees.
    pub trees: u64,
    /// Sidebars kept for the article's menu, and their links.
    pub sidebars: u64,
    pub sidebar_links: u64,
    pub citations_dropped: u64,
}

impl std::ops::AddAssign for Stats {
    fn add_assign(&mut self, o: Self) {
        self.links += o.links;
        self.unresolved_links += o.unresolved_links;
        self.formulas += o.formulas;
        self.formulas_drawn += o.formulas_drawn;
        self.images += o.images;
        self.images_skipped += o.images_skipped;
        self.tables += o.tables;
        self.trees += o.trees;
        self.sidebars += o.sidebars;
        self.sidebar_links += o.sidebar_links;
        self.citations_dropped += o.citations_dropped;
    }
}

pub struct Extracted {
    pub article: Article,
    /// Flags the writer cannot work out from the content (disambiguation).
    pub flags: u16,
    pub stats: Stats,
    /// The images the content refers to, by index.
    pub images: Vec<ImageUse>,
}

/// Links to places in the article itself wait for their section number in
/// this range of [`Place::Section`].
const PENDING: u32 = 1 << 31;

/// Whether an element id names a place someone may link to, rather than
/// being Parsoid's own (`mwAZY`, `mw-reference-text-...`) or a citation's.
fn is_named_place(id: &str) -> bool {
    !(id.is_empty() || id.starts_with("mw") || id.starts_with("cite_") || id.starts_with("CITEREF"))
}

/// Extracts article `self_id`, whose archive path is `path`.
pub fn extract(
    html: &str,
    title: &str,
    path: &str,
    self_id: u32,
    resolver: &dyn Resolver,
) -> Extracted {
    let doc = Html::parse_document(html);
    let root = content_root(&doc);
    let text_px = body_text_px(&doc);
    let referenced = root
        .descendants()
        .any(|n| element(&n).is_some_and(|e| has_class(e, "references")));
    let mut cx = Cx {
        path,
        self_id,
        resolver,
        tables: Vec::new(),
        infobox: None,
        sidebars: Vec::new(),
        stats: Stats::default(),
        flags: 0,
        pending: Vec::new(),
        headings: 0,
        marks: Vec::new(),
        in_cell: 0,
        appendix: appendix_entries(root, referenced),
        referenced,
        title_coords: None,
        notes: notes_in(root),
        images: Vec::new(),
        image_slots: HashMap::new(),
        text_px,
    };
    let mut flow = Flow {
        top: true,
        ..Default::default()
    };
    cx.flow_children(root, &mut flow);
    flow.flush();
    let (mut body, mut anchors, kept) =
        drop_empty_headings(flow.blocks, flow.anchors, &flow.left_out);
    if let Some(run) = cx.title_coords.take() {
        body.insert(0, Block::Para(run));
        anchors.insert(0, None);
    }

    // Number the remaining top-level headings as the table of contents does,
    // and find each named place's section. The anchors headings get by rule
    // (spec 7.2) need not be stored; the others go in the article's list.
    let texts: Vec<String> = body
        .iter()
        .filter_map(|b| match b {
            Block::Heading { content, .. } => Some(plain_text(content)),
            _ => None,
        })
        .collect();
    let mut sections: HashMap<u32, u32> = HashMap::new();
    let mut listed: Vec<Anchor> = Vec::new();
    let mut n = 0;
    for (b, a) in body.iter().zip(&anchors) {
        if matches!(b, Block::Heading { .. }) {
            n += 1;
            let by_rule = heading_anchor_hash(&texts[n as usize - 1]);
            sections.entry(by_rule).or_insert(n);
            if let Some(a) = a {
                let hash = anchor_hash(a);
                if hash != by_rule && !sections.contains_key(&hash) {
                    sections.insert(hash, n);
                    listed.push(Anchor { hash, section: n });
                }
            }
        }
    }
    for (name, heading) in &cx.marks {
        let section = match *heading {
            0 => 0,
            raw => kept[raw as usize - 1],
        };
        let hash = anchor_hash(name);
        // Places in the lead need nothing: links open at the top anyway.
        if section > 0 && !sections.contains_key(&hash) {
            sections.insert(hash, section);
            listed.push(Anchor { hash, section });
        }
    }
    let pending = std::mem::take(&mut cx.pending);
    let mut article = Article {
        title: title.to_string(),
        body,
        tables: cx.tables,
        infobox: cx.infobox,
        anchors: listed,
        sidebars: cx.sidebars,
    };
    xwa_format::content::for_each_link_mut(&mut article, &mut |_, place| {
        if let Place::Section(n) = place
            && *n >= PENDING
        {
            let hash = pending[(*n - PENDING) as usize];
            *place = Place::Section(sections.get(&hash).copied().unwrap_or(0));
        }
    });
    Extracted {
        article,
        flags: cx.flags,
        stats: cx.stats,
        images: cx.images,
    }
}

/// The body text size the page's skin sets, in CSS pixels: Vector 2022's
/// font size setting is a class on the root element (small 14, standard 16,
/// large 20). Other skins set 16.
fn body_text_px(doc: &Html) -> f32 {
    let root = doc.root_element().value();
    if root
        .classes()
        .any(|c| c == "vector-feature-custom-font-size-clientpref-0")
    {
        14.0
    } else if root
        .classes()
        .any(|c| c == "vector-feature-custom-font-size-clientpref-2")
    {
        20.0
    } else {
        16.0
    }
}

/// The element holding the article text: Parsoid's `mw-parser-output`,
/// else the skin's content container, else the body.
fn content_root(doc: &Html) -> NodeRef<'_, Node> {
    let mut content_text = None;
    let mut body = None;
    for n in doc.tree.root().descendants() {
        if let Some(e) = n.value().as_element() {
            if has_class(e, "mw-parser-output") {
                return n;
            }
            if content_text.is_none() && e.id() == Some("mw-content-text") {
                content_text = Some(n);
            }
            if body.is_none() && e.name() == "body" {
                body = Some(n);
            }
        }
    }
    content_text.or(body).unwrap_or_else(|| doc.tree.root())
}

fn has_class(e: &Element, class: &str) -> bool {
    e.classes().any(|c| c == class)
}

/// A tick or cross drawn as a small picture ({{tick}}, {{cross}}, {{Yes
/// check}}, the marks in comparison tables), as the character it stands
/// for: sharp at any size, and there even in ZIMs without pictures, which
/// keep only the picture's alt text. Known by that text (or its title), on
/// a picture no taller than a line.
fn symbol_image(node: NodeRef<'_, Node>) -> Option<&'static str> {
    let img = node
        .descendants()
        .find_map(|d| element(&d).filter(|e| e.name() == "img"))?;
    let small = |name: &str| {
        img.attr(name)
            .and_then(|v| v.trim().parse::<u32>().ok())
            .is_none_or(|v| v <= 24)
    };
    if !small("height") || !small("width") {
        return None;
    }
    let title = node
        .descendants()
        .find_map(|d| element(&d).and_then(|e| e.attr("title")));
    [img.attr("alt"), title]
        .into_iter()
        .flatten()
        .find_map(|t| symbol_word(t.trim()))
}

fn symbol_word(t: &str) -> Option<&'static str> {
    const YES: &[&str] = &[
        "yes",
        "tick",
        "check",
        "checked",
        "check mark",
        "checkmark",
        "done",
        "✓",
        "✔",
        "yes check",
        "green tick",
        "support",
        "included",
    ];
    const NO: &[&str] = &[
        "no", "cross", "x mark", "✗", "✘", "red x", "oppose", "excluded",
    ];
    let t = t.to_lowercase();
    if YES.contains(&t.as_str()) {
        Some("✓")
    } else if NO.contains(&t.as_str()) {
        Some("✗")
    } else {
        None
    }
}

/// The mark a comparison-table cell's class stands for (Wikipedia's
/// `table-yes`, `table-no` and their variants).
fn verdict_class(e: &Element) -> Option<&'static str> {
    if e.classes().any(|c| matches!(c, "table-yes" | "table-yes2")) {
        Some("✓")
    } else if e.classes().any(|c| matches!(c, "table-no" | "table-no2")) {
        Some("✗")
    } else {
        None
    }
}

/// A series' navigation box: kept for the article's menu (spec 7.5).
fn is_sidebar(e: &Element) -> bool {
    has_class(e, "sidebar") || has_class(e, "vertical-navbox")
}

/// Elements that never carry article text.
fn is_chrome(e: &Element) -> bool {
    const TAGS: &[&str] = &[
        "style", "script", "link", "meta", "noscript", "template", "head", "title", "button",
        "input", "select", "textarea", "form", "audio", "video", "source", "track", "map", "area",
        "iframe", "object", "embed", "svg", "canvas",
    ];
    const CLASSES: &[&str] = &[
        "noprint",
        "navbox",
        "navbox-styles",
        "vertical-navbox",
        "sidebar",
        "metadata",
        "ambox",
        "tmbox",
        "ombox",
        "cmbox",
        "fmbox",
        "imbox",
        "mbox-small",
        "sistersitebox",
        "side-box",
        "portalbox",
        "portal",
        "mw-empty-elt",
        "mw-editsection",
        // The edit link of an excerpt's note ("This section is an excerpt
        // from ... [edit]").
        "mw-editsection-like",
        // The " / " between a coordinate's two forms, of which one is kept.
        "geo-multi-punct",
        // "Media related to ... at Wikimedia Commons", and German
        // Wikipedia's "Commons: X – Album mit Bildern".
        "sister-inline",
        "sisterproject",
        "reference",
        "mw-ref",
        "reflist",
        "refbegin",
        "mw-references-wrap",
        "references",
        "mw-cite-backlink",
        "catlinks",
        "printfooter",
        "toc",
        "mw-jump-link",
        "shortdescription",
        "authority-control",
        "asbox",
        "mw-indicators",
        "geo-nondefault",
        "mwe-math-mathml-a11y",
    ];
    if TAGS.contains(&e.name()) {
        return true;
    }
    if e.classes().any(|c| CLASSES.contains(&c)) {
        return true;
    }
    if e.attr("role") == Some("navigation")
        || matches!(e.id(), Some("toc" | "catlinks" | "coordinates"))
    {
        return true;
    }
    e.attr("style").is_some_and(|s| {
        let s: String = s
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        s.contains("display:none")
    })
}

fn is_block_tag(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "section"
            | "ul"
            | "ol"
            | "dl"
            | "table"
            | "figure"
            | "blockquote"
            | "pre"
            | "hr"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "center"
    )
}

fn heading_level(name: &str) -> Option<u8> {
    match name {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    }
}

fn is_display_math(e: &Element) -> bool {
    e.name() == "span" && has_class(e, "mwe-math-element") && has_class(e, "mwe-math-element-block")
}

fn style_of(e: &Element) -> Option<Style> {
    if has_class(e, "smallcaps") {
        return Some(Style::SmallCaps);
    }
    let style: String = e
        .attr("style")?
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    if style.contains("font-style:italic") {
        Some(Style::Italic)
    } else if style.contains("font-weight:bold") || style.contains("font-weight:700") {
        Some(Style::Bold)
    } else if style.contains("font-variant:small-caps") {
        Some(Style::SmallCaps)
    } else {
        None
    }
}

fn element<'a>(n: &NodeRef<'a, Node>) -> Option<&'a Element> {
    n.value().as_element()
}

fn child_elements<'a>(
    n: NodeRef<'a, Node>,
) -> impl Iterator<Item = (NodeRef<'a, Node>, &'a Element)> {
    n.children()
        .filter_map(|c| c.value().as_element().map(|e| (c, e)))
}

/// Whether a list item is a link to another website: its first words are
/// in an external link (Parsoid's `rel="mw:ExtLink"`, or class `external`),
/// as in "External links" sections in any language, and it says at most
/// `say` characters besides its links.
fn is_external_entry(li: NodeRef<'_, Node>, say: usize) -> bool {
    // Whether a text node is inside a link to another website. A link to
    // another language's Wikipedia (class `extiw`) names an article, so it
    // is content, not another website.
    let external = |text: NodeRef<'_, Node>| {
        text.ancestors()
            .take_while(|a| a.id() != li.id())
            .filter_map(|a| element(&a))
            .any(|e| {
                e.name() == "a"
                    && !has_class(e, "extiw")
                    && (e.attr("rel").is_some_and(|r| r.contains("mw:ExtLink"))
                        || has_class(e, "external"))
            })
    };
    let texts: Vec<_> = li
        .descendants()
        .filter(|d| matches!(d.value(), Node::Text(t) if !t.trim().is_empty()))
        .collect();
    // Its first words, after any opening quotation mark.
    let Some(&first) = texts.iter().find(|t| match t.value() {
        Node::Text(s) => s.chars().any(char::is_alphanumeric),
        _ => false,
    }) else {
        return false;
    };
    if introduced(first, li) {
        return false;
    }
    // What the entry says besides its links: an archive note ("Archived
    // 2012-09-08 at the Wayback Machine") is little.
    let besides: usize = texts
        .iter()
        .filter(|t| !external(**t))
        .map(|t| match t.value() {
            Node::Text(s) => s.trim().chars().count(),
            _ => 0,
        })
        .sum();
    external(first) && besides <= say
}

/// The number of characters of text, besides spaces, in `n` that a reader
/// sees: not in styles or hidden parts (coordinates shown only beside the
/// title).
fn shown_chars(n: NodeRef<'_, Node>) -> usize {
    n.children()
        .map(|c| match c.value() {
            Node::Text(t) => t.chars().filter(|c| !c.is_whitespace()).count(),
            Node::Element(e) if !is_chrome(e) => shown_chars(c),
            _ => 0,
        })
        .sum()
}

/// Whether a list entry links to other websites and to no article, and
/// says at most `say` characters besides its links ("Agency for Toxic
/// Substances and Disease Registry: Chlorine", not a vote with its reasons).
fn links_only_elsewhere(li: NodeRef<'_, Node>, say: usize) -> bool {
    let mut external = false;
    let mut besides = 0;
    for d in li.descendants() {
        match d.value() {
            Node::Text(t) => {
                let linked = d
                    .ancestors()
                    .take_while(|a| a.id() != li.id())
                    .any(|a| element(&a).is_some_and(|e| e.name() == "a"));
                if !linked {
                    besides += t.trim().chars().count();
                }
            }
            Node::Element(e) if e.name() == "a" => {
                if e.attr("rel").is_some_and(|r| r.contains("mw:WikiLink")) || has_class(e, "extiw")
                {
                    return false;
                }
                external |= has_class(e, "external") && !introduced(d, li);
            }
            _ => {}
        }
    }
    external && besides <= say
}

/// The explanatory notes of a page, by the id of their entry, with their
/// label as the marks in the text show it. They are the entries of lists of
/// references in a group of their own ("lower-alpha" for "[a]", "note" for
/// "[note 1]", a draft's "R1 –"), except those that are citations.
fn notes_in(root: NodeRef<'_, Node>) -> HashMap<String, String> {
    const STYLED: [&str; 5] = [
        "lower-alpha",
        "upper-alpha",
        "lower-roman",
        "upper-roman",
        "lower-greek",
    ];
    let mut notes = HashMap::new();
    for ol in root.descendants() {
        let Some(group) = element(&ol)
            .filter(|e| e.name() == "ol" && has_class(e, "mw-references"))
            .and_then(|e| e.attr("data-mw-group"))
            .filter(|g| !g.trim().is_empty())
        else {
            continue;
        };
        // A citation in a group of its own ("source") is no note: most of
        // its text is a citation, or links to other websites ("Curaçao -
        // List of Champions. RSSSF."). Nor is the rest of a group of mostly
        // such entries.
        let citation = |li: NodeRef<'_, Node>| {
            let sourced: usize = li
                .descendants()
                .filter(|d| {
                    element(d).is_some_and(|e| {
                        e.name() == "cite"
                            || has_class(e, "citation")
                            || (e.name() == "a" && has_class(e, "external"))
                    }) && !d.ancestors().any(|a| {
                        element(&a).is_some_and(|e| {
                            e.name() == "cite"
                                || has_class(e, "citation")
                                || (e.name() == "a" && has_class(e, "external"))
                        })
                    })
                })
                .map(|d| shown_chars(d))
                .sum();
            let text = li
                .children()
                .filter(|c| element(c).is_some_and(|e| has_class(e, "mw-reference-text")))
                .map(|c| shown_chars(c))
                .sum::<usize>();
            sourced * 2 >= text
        };
        let entries: Vec<_> = child_elements(ol)
            .filter(|(_, le)| le.name() == "li")
            .collect();
        let citations = entries.iter().filter(|(li, _)| citation(*li)).count();
        if citations * 2 >= entries.len() {
            continue;
        }
        for (li, le) in entries {
            let (Some(id), Some(number)) = (le.id(), le.attr("data-mw-footnote-number")) else {
                continue;
            };
            if citation(li) {
                continue;
            }
            let label = if STYLED.contains(&group) {
                format!("[{number}]")
            } else {
                format!("[{group} {number}]")
            };
            notes.insert(id.to_string(), label);
        }
    }
    notes
}

/// Classes of lists of references.
const REFERENCE_LISTS: [&str; 4] = ["references", "reflist", "refbegin", "mw-references-wrap"];

/// Whether `n` in list entry `li` is a name the text introduces, which is
/// content even when it links to its website: in a contact card (the hCard
/// microformat of Wikivoyage's listings), or bold ("**IMC Cinema** is on
/// Barrack St.").
fn introduced(n: NodeRef<'_, Node>, li: NodeRef<'_, Node>) -> bool {
    n.ancestors()
        .take_while(|a| a.id() != li.id())
        .filter_map(|a| element(&a))
        .any(|e| {
            matches!(e.name(), "b" | "strong") || has_class(e, "vcard") || has_class(e, "h-card")
        })
}

/// The list entries after the article's last paragraph of prose and last
/// footnote mark: its appendix, where "External links" ("Weblinks",
/// "Liens externes", ...) is. Each comes with whether it is after the list
/// of references too. In a page without
/// references only its last section counts: in Wikivoyage or the
/// OpenStreetMap wiki, links to other websites are places to go, or what a
/// page lists ("Software libraries"), in any section.
fn appendix_entries(root: NodeRef<'_, Node>, referenced: bool) -> HashMap<NodeId, bool> {
    let nodes: Vec<_> = root.descendants().collect();
    // A paragraph of the text itself, rather than one in a list, a table or
    // a box, or a line introducing links ("Official websites:").
    let prose = |n: &NodeRef<'_, Node>| {
        element(n).is_some_and(|e| e.name() == "p")
            && !n.ancestors().filter_map(|a| element(&a)).any(|a| {
                matches!(
                    a.name(),
                    "li" | "dd" | "dt" | "table" | "figure" | "blockquote"
                ) || is_chrome(a)
            })
            && shown_chars(*n) >= 80
    };
    // A footnote mark in the text, not in a list of references: the text
    // cites its sources, an appendix doesn't ("TMF loading: TMF tests
    // simulate ... [81]" in a list after the last paragraph).
    let cited = |n: &NodeRef<'_, Node>| {
        element(n).is_some_and(|e| has_class(e, "reference") || has_class(e, "mw-ref"))
            && !n
                .ancestors()
                .filter_map(|a| element(&a))
                .any(|a| REFERENCE_LISTS.iter().any(|c| has_class(a, c)))
    };
    let mut start = nodes
        .iter()
        .rposition(|n| prose(n) || cited(n))
        .map_or(0, |i| i + 1);
    // Where the list of references ends. Before it come the article's own
    // lists, of works, awards or places ("Works by Mantell"), and after it
    // "Further reading" and "External links", except where the references
    // come last (as in German, after "Weblinks").
    let mut refs_end = start;
    if referenced {
        let refs = |n: &NodeRef<'_, Node>| {
            element(n).is_some_and(|e| REFERENCE_LISTS.iter().any(|c| has_class(e, c)))
        };
        if let Some(i) = nodes.iter().rposition(refs) {
            refs_end = refs_end.max(i + nodes[i].descendants().count());
        }
    } else {
        // Its last section, unless that has prose of its own: then it is
        // text ("Dover: Town & Pier 1598873" under a paragraph about them).
        let heading = |n: &NodeRef<'_, Node>| {
            element(n).is_some_and(|e| matches!(e.name(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6"))
        };
        match nodes.iter().rposition(heading) {
            Some(i) if i + 1 >= start => start = i + 1,
            _ => return HashMap::new(),
        }
        refs_end = start;
    }
    // In a page without references, an entry under another is text: a
    // quote's source in Wikiquote ("A Grammar of the Persian Language
    // (1771)"), not a link of "External links".
    let nested = |n: &NodeRef<'_, Node>| {
        !referenced
            && n.ancestors()
                .skip(1)
                .any(|a| element(&a).is_some_and(|e| e.name() == "li"))
    };
    nodes
        .iter()
        .enumerate()
        .skip(start)
        .filter(|(_, n)| element(n).is_some_and(|e| e.name() == "li") && !nested(n))
        .map(|(i, n)| (n.id(), i >= refs_end))
        .collect()
}

/// Whether every data cell of a table starts with a link to another
/// website, as a box of external media does. A row naming what its links
/// are ("MeSH | D018496") is data, and so is the table.
fn is_external_links_table(table: NodeRef<'_, Node>) -> bool {
    let cells: Vec<_> = table
        .descendants()
        .filter(|d| element(d).is_some_and(|e| e.name() == "td"))
        .collect();
    let labelled = cells.iter().any(|c| {
        c.parent()
            .is_some_and(|tr| child_elements(tr).any(|(_, e)| e.name() == "th"))
    });
    !cells.is_empty() && !labelled && cells.into_iter().all(|c| is_external_entry(c, 40))
}

fn text_content(n: NodeRef<'_, Node>) -> String {
    let mut s = String::new();
    for d in n.descendants() {
        if let Node::Text(t) = d.value() {
            s.push_str(t);
        }
    }
    s
}

/// Blocks in progress, with loose inline content gathered into a paragraph.
#[derive(Default)]
struct Flow {
    blocks: Vec<Block>,
    /// Heading anchors, parallel to `blocks`.
    anchors: Vec<Option<String>>,
    run: Vec<Inline>,
    /// The article's own flow, whose headings make the table of contents.
    top: bool,
    /// Where blocks of the page were left out, as the number of blocks
    /// before: what tells a section whose lists went from one with only a
    /// bold line in it.
    left_out: Vec<usize>,
}

impl Flow {
    fn leave_out(&mut self) {
        self.left_out.push(self.blocks.len());
    }

    fn flush(&mut self) {
        let mut run = std::mem::take(&mut self.run);
        normalize(&mut run);
        if !run.is_empty() {
            self.blocks.push(Block::Para(run));
            self.anchors.push(None);
        }
    }

    fn block(&mut self, b: Block) {
        self.anchored(b, None);
    }

    fn anchored(&mut self, b: Block, anchor: Option<String>) {
        self.flush();
        self.blocks.push(b);
        self.anchors.push(anchor);
    }

    fn finish(mut self) -> Vec<Block> {
        self.flush();
        self.blocks
    }
}

struct Cx<'a> {
    path: &'a str,
    self_id: u32,
    resolver: &'a dyn Resolver,
    tables: Vec<Table>,
    infobox: Option<Infobox>,
    sidebars: Vec<Sidebar>,
    stats: Stats,
    flags: u16,
    /// Anchor hashes of places in this article that links wait for.
    pending: Vec<u32>,
    /// Top-level headings so far.
    headings: u32,
    /// Named places in the text, with the number of top-level headings
    /// before them.
    marks: Vec<(String, u32)>,
    /// Inside a table cell or infobox, where tables flatten to text.
    in_cell: u32,
    /// The list entries after the last paragraph of prose, with whether
    /// they come after the list of references too.
    appendix: HashMap<NodeId, bool>,
    /// Whether the article has references, as an encyclopedia's does.
    referenced: bool,
    /// Coordinates shown beside the title.
    title_coords: Option<Vec<Inline>>,
    /// The explanatory notes kept, by the id of their entry: their label
    /// as the text's marks show it ("[a]").
    notes: HashMap<String, String>,
    images: Vec<ImageUse>,
    /// Image key to its index in `images`.
    image_slots: HashMap<u32, u32>,
    /// The page's body text size in CSS pixels, which image sizes in the
    /// HTML are relative to.
    text_px: f32,
}

impl Cx<'_> {
    fn flow_children(&mut self, node: NodeRef<'_, Node>, flow: &mut Flow) {
        for child in node.children() {
            self.flow_node(child, flow);
        }
    }

    fn flow_node(&mut self, node: NodeRef<'_, Node>, flow: &mut Flow) {
        let e = match node.value() {
            Node::Text(t) => {
                flow.run.push(Inline::Text(t.to_string()));
                return;
            }
            Node::Element(e) => e,
            _ => return,
        };
        if e.name() == "meta" && e.attr("property") == Some("mw:PageProp/disambiguation") {
            self.flags |= article_flags::DISAMBIGUATION;
        }
        if is_sidebar(e) && self.in_cell == 0 {
            self.sidebar(node);
            return;
        }
        if self.title_coordinates(node, e) {
            return;
        }
        if let Some(mark) = self.note_mark(node, e) {
            flow.run.push(mark);
            return;
        }
        if REFERENCE_LISTS.iter().any(|c| has_class(e, c)) && self.notes_list(node, flow) {
            return;
        }
        if is_chrome(e) {
            self.count_dropped(node, e);
            // A list of references, whose labels ("Citations") may be
            // left without it.
            if REFERENCE_LISTS.iter().any(|c| has_class(e, c)) {
                flow.leave_out();
            }
            return;
        }
        if let Some(level) = heading_level(e.name()) {
            self.heading(node, e, level, flow);
            return;
        }
        self.note_place(e);
        match e.name() {
            // "Media related to ... at Wikimedia Commons" and its kin: a
            // line about another site, after its logo.
            "p" if child_elements(node)
                .find(|(_, ce)| ce.name() != "style")
                .is_some_and(|(_, ce)| has_class(ce, "sister-inline-image")) =>
            {
                flow.leave_out();
            }
            "p" => {
                flow.flush();
                self.flow_children(node, flow);
                flow.flush();
            }
            "ul" | "ol" => {
                if has_class(e, "gallery") {
                    self.gallery(node, flow);
                } else if self.in_cell == 0 && is_link_or_citation_list(node, &self.appendix) {
                    self.stats.citations_dropped += 1;
                    flow.leave_out();
                } else if let Some(b) = self.list(node, e, flow) {
                    flow.block(b);
                }
            }
            "dl" => {
                if let Some(b) = self.definition_list(node) {
                    flow.block(b);
                }
            }
            "blockquote" => {
                let mut inner = Flow::default();
                self.flow_children(node, &mut inner);
                let blocks = inner.finish();
                if !blocks.is_empty() {
                    flow.block(Block::Quote(blocks));
                }
            }
            "pre" => {
                let text = tidy_pre(&text_content(node));
                if !text.is_empty() {
                    flow.block(Block::Pre(text));
                }
            }
            "hr" => flow.block(Block::Rule),
            "table" => self.table(node, e, flow),
            "figure" => {
                let caption = child_elements(node)
                    .find(|(_, ce)| ce.name() == "figcaption")
                    .map(|(c, _)| c);
                self.figure(node, caption, flow);
            }
            "br" => flow.run.push(Inline::Break),
            _ if e.name() == "img"
                || e.attr("typeof").is_some_and(|t| t.starts_with("mw:File")) =>
            {
                // An image on its own in running text: an icon if small, else a figure.
                if let Some(sym) = symbol_image(node) {
                    flow.run.push(Inline::Text(sym.into()));
                } else if let Some((image, height)) = self.image(node, true) {
                    if self.images[image as usize].kind == Kind::Icon {
                        flow.run.push(Inline::Icon { image, height });
                    } else {
                        flow.block(Block::Figure {
                            image,
                            caption: Vec::new(),
                        });
                    }
                }
            }
            _ if is_display_math(e) => match self.formula(node, true) {
                Ok(f) => flow.block(Block::MathBlock(f)),
                Err(mut run) => {
                    normalize(&mut run);
                    if !run.is_empty() {
                        flow.block(Block::Para(run));
                    }
                }
            },
            "div" if has_class(e, "mw-heading") => {
                // The heading element inside carries the level and anchor.
                match child_elements(node)
                    .find_map(|(c, ce)| heading_level(ce.name()).map(|l| (c, ce, l)))
                {
                    Some((c, ce, level)) => self.heading(c, ce, level, flow),
                    None => self.flow_children(node, flow),
                }
            }
            "div" if has_class(e, "hatnote") => {
                let mut run = Vec::new();
                self.inline_children(node, &mut run);
                normalize(&mut run);
                if !run.is_empty() {
                    flow.block(Block::Para(vec![styled(Style::Italic, run)]));
                }
            }
            "div" if has_class(e, "hidden-begin") => {
                // A collapsible box ("Titles and succession"): its title
                // only when something of its content is kept.
                let mut inner = Flow::default();
                for (c, ce) in child_elements(node) {
                    if !has_class(ce, "hidden-title") {
                        self.flow_node(c, &mut inner);
                    }
                }
                let content = inner.finish();
                if content.is_empty() {
                    flow.leave_out();
                } else {
                    for (c, ce) in child_elements(node) {
                        if has_class(ce, "hidden-title") {
                            // A title of lists or paragraphs keeps their
                            // shape ("- Mathematical functions."); a line
                            // of text is bold, as the box shows it.
                            if c.descendants().any(|d| {
                                element(&d)
                                    .is_some_and(|e| matches!(e.name(), "ul" | "ol" | "dl" | "p"))
                            }) {
                                self.flow_children(c, flow);
                                continue;
                            }
                            let mut run = Vec::new();
                            self.inline_children(c, &mut run);
                            normalize(&mut run);
                            if !run.is_empty() {
                                flow.block(Block::Para(vec![styled(Style::Bold, run)]));
                            }
                        }
                    }
                    for b in content {
                        flow.block(b);
                    }
                }
            }
            "div" if has_class(e, "gallery") => self.gallery(node, flow),
            "div" if has_class(e, "thumb") => {
                let caption = node
                    .descendants()
                    .find(|d| element(d).is_some_and(|de| has_class(de, "thumbcaption")));
                let clades = clades_in(node);
                if clades.is_empty() {
                    self.figure(node, caption, flow);
                } else {
                    // A cladogram framed as a figure.
                    let mut run = Vec::new();
                    if let Some(c) = caption {
                        self.inline_children(c, &mut run);
                        normalize(&mut run);
                    }
                    for (i, clade) in clades.into_iter().enumerate() {
                        let caption = if i == 0 {
                            std::mem::take(&mut run)
                        } else {
                            Vec::new()
                        };
                        self.cladogram(clade, caption, flow);
                    }
                }
            }
            name if is_block_tag(name) => self.flow_children(node, flow),
            // Inline wrappers that hold blocks (a transclusion span around a
            // div, say) are walked as blocks so paragraphs stay separate.
            _ if node.descendants().skip(1).any(|d| {
                element(&d).is_some_and(|de| is_block_tag(de.name()) || is_display_math(de))
            }) =>
            {
                self.flow_children(node, flow);
            }
            _ => self.inline_node(node, &mut flow.run),
        }
    }

    /// The first image in `node` (or `node` itself), as an index into
    /// `self.images`, with the height to draw it at in a line of text (an
    /// ICON's, spec 7.3). `inline` images that are small become icons.
    fn image(&mut self, node: NodeRef<'_, Node>, inline: bool) -> Option<(u32, u8)> {
        let img = node.descendants().find_map(|d| {
            element(&d).filter(|e| {
                e.name() == "img" && !e.classes().any(|c| c.starts_with("mwe-math-fallback"))
            })
        })?;
        let key = img
            .attr("src")
            .and_then(|src| resolve_href(self.path, src))
            .and_then(|target| self.resolver.image(&target.path));
        let Some(key) = key else {
            self.stats.images_skipped += 1;
            return None;
        };
        let dim = |name: &str| img.attr(name).and_then(|v| v.trim().parse::<u32>().ok());
        let small =
            matches!((dim("width"), dim("height")), (Some(w), Some(h)) if w <= 64 && h <= 64);
        let drawing = img.attr("data-file-type") == Some("drawing")
            || img.attr("src").is_some_and(|s| s.contains(".svg."));
        let kind = if inline && small {
            Kind::Icon
        } else if drawing {
            Kind::Drawing
        } else {
            Kind::Photo
        };
        let source_size = (
            dim("data-file-width").unwrap_or(0),
            dim("data-file-height").unwrap_or(0),
        );
        // The height the page draws it at: as given, or from the width
        // given and the original's proportions; else one line of text.
        let height_px = match (dim("width"), dim("height"), source_size) {
            (_, Some(h), _) => Some(h as f32),
            (Some(w), None, (sw, sh)) if sw > 0 => Some(w as f32 * sh as f32 / sw as f32),
            _ => None,
        };
        let height = height_px.map_or(16.0, |h| (h * 16.0 / self.text_px).round());
        let height = height.clamp(1.0, 255.0) as u8;
        self.stats.images += 1;
        let next = self.images.len() as u32;
        let images = &mut self.images;
        let index = *self.image_slots.entry(key).or_insert_with(|| {
            images.push(ImageUse {
                key,
                kind,
                source_size,
            });
            next
        });
        Some((index, height))
    }

    fn figure(
        &mut self,
        node: NodeRef<'_, Node>,
        caption: Option<NodeRef<'_, Node>>,
        flow: &mut Flow,
    ) {
        let Some((image, _)) = self.image(node, false) else {
            return;
        };
        let mut run = Vec::new();
        if let Some(c) = caption {
            self.inline_children(c, &mut run);
            normalize(&mut run);
        }
        flow.block(Block::Figure {
            image,
            caption: run,
        });
    }

    fn gallery(&mut self, node: NodeRef<'_, Node>, flow: &mut Flow) {
        let mut items = Vec::new();
        let boxes: Vec<NodeRef<Node>> = node
            .descendants()
            .filter(|d| element(d).is_some_and(|e| has_class(e, "gallerybox")))
            .collect();
        for b in boxes {
            let Some((image, _)) = self.image(b, false) else {
                continue;
            };
            let mut caption = Vec::new();
            if let Some(t) = b
                .descendants()
                .find(|d| element(d).is_some_and(|e| has_class(e, "gallerytext")))
            {
                self.inline_children(t, &mut caption);
                normalize(&mut caption);
            }
            items.push((image, caption));
        }
        if !items.is_empty() {
            flow.block(Block::Gallery(items));
        }
    }

    /// Remembers a named place (an `{{anchor}}`, say) and its section.
    fn note_place(&mut self, e: &Element) {
        if let Some(id) = e.id().filter(|id| is_named_place(id)) {
            self.marks.push((id.to_string(), self.headings));
        }
    }

    fn heading(&mut self, node: NodeRef<'_, Node>, e: &Element, level: u8, flow: &mut Flow) {
        let mut content = Vec::new();
        let marks_before = self.marks.len();
        self.inline_children(node, &mut content);
        normalize(&mut content);
        if content.is_empty() {
            return;
        }
        if flow.top {
            // Named places inside the heading (the old-style anchors Parsoid
            // keeps for old links) belong to its section.
            self.headings += 1;
            for mark in &mut self.marks[marks_before..] {
                mark.1 = self.headings;
            }
        }
        // Parsoid puts the anchor on the heading; the old parser on a span inside.
        let anchor = e.id().map(str::to_string).or_else(|| {
            node.descendants().find_map(|d| {
                element(&d)
                    .filter(|de| has_class(de, "mw-headline"))
                    .and_then(|de| de.id())
                    .map(str::to_string)
            })
        });
        flow.anchored(Block::Heading { level, content }, anchor);
    }

    /// Coordinates Wikipedia shows only beside the title, kept for a line
    /// of their own at the top: in the text they are hidden. In an infobox,
    /// where they are its "Coordinates" row, they stay in place.
    fn title_coordinates(&mut self, node: NodeRef<'_, Node>, e: &Element) -> bool {
        if !has_class(e, "geo-inline-hidden") || self.in_cell > 0 {
            return false;
        }
        if self.title_coords.is_none() {
            let mut run = Vec::new();
            for c in node.children() {
                self.inline_node(c, &mut run);
            }
            normalize(&mut run);
            if !run.is_empty() {
                self.title_coords = Some(run);
            }
        }
        true
    }

    /// A footnote mark of an explanatory note kept ("[a]"): a link to the
    /// note, in superscript. Marks of citations go.
    fn note_mark(&mut self, node: NodeRef<'_, Node>, e: &Element) -> Option<Inline> {
        if !(has_class(e, "mw-ref") || has_class(e, "reference")) || self.notes.is_empty() {
            return None;
        }
        let id = node.descendants().find_map(|d| {
            let a = element(&d).filter(|a| a.name() == "a")?;
            Some(a.attr("href")?.split_once("#")?.1.to_string())
        })?;
        let label = self.notes.get(&id)?.clone();
        self.pending.push(anchor_hash(&id));
        Some(Inline::Link {
            article: self.self_id,
            place: Place::Section(PENDING + self.pending.len() as u32 - 1),
            content: vec![styled(Style::Superscript, vec![Inline::Text(label)])],
        })
    }

    /// A list of explanatory notes ("Notes", or a group of its own such as
    /// a draft's trades): kept as a list, each note after its label, where
    /// its marks lead. Whether it was one.
    fn notes_list(&mut self, node: NodeRef<'_, Node>, flow: &mut Flow) -> bool {
        let mut items = Vec::new();
        for li in node.descendants() {
            let Some(id) = element(&li)
                .filter(|e| e.name() == "li")
                .and_then(|e| e.id())
            else {
                continue;
            };
            let Some(label) = self.notes.get(id).cloned() else {
                continue;
            };
            self.marks.push((id.to_string(), self.headings));
            let mut f = Flow::default();
            f.run.push(Inline::Text(format!("{label} ")));
            for c in li.children() {
                if element(&c).is_some_and(|ce| has_class(ce, "mw-reference-text")) {
                    self.flow_children(c, &mut f);
                }
            }
            let blocks = f.finish();
            if !blocks.is_empty() {
                items.push(blocks);
            }
        }
        if items.is_empty() {
            return false;
        }
        flow.block(Block::List {
            kind: ListKind::Bullet,
            items,
        });
        true
    }

    fn count_dropped(&mut self, node: NodeRef<'_, Node>, e: &Element) {
        if has_class(e, "reference") || has_class(e, "mw-ref") {
            self.stats.citations_dropped += 1;
        } else if !matches!(e.name(), "style" | "script" | "link" | "meta") {
            self.stats.images_skipped += count_images(node);
        }
    }

    fn list(&mut self, node: NodeRef<'_, Node>, e: &Element, flow: &mut Flow) -> Option<Block> {
        let kind = if e.name() == "ol" {
            ListKind::Number
        } else {
            ListKind::Bullet
        };
        // An entry that starts with a link to another website goes nowhere
        // offline, even when it names an article after it ("Archived ...
        // at the Wayback Machine"): "External links" in any language. Only
        // in the appendix, after the references (before them, only a whole
        // list of such links goes): in the text such an entry is a place to
        // go ("TUIfly flies from Amsterdam"), and in tables and infoboxes
        // such links are values. In an article with references, a line
        // about the website goes with it; elsewhere a description
        // ("BrianQC – has an open C level API for ...") may be the page's
        // content, and keeps it. There, too, an entry whose only links go to
        // other websites ("Agency for Toxic Substances and Disease Registry:
        // Chlorine"). And only from a list mostly of them: in a list of
        // books, the one that links to its copy online stays.
        let say = if self.referenced { 200 } else { 40 };
        let entries: Vec<_> = child_elements(node)
            .filter(|(_, ce)| ce.name() == "li" && !is_chrome(ce))
            .collect();
        let elsewhere: Vec<bool> = entries
            .iter()
            .map(|(li, _)| {
                self.in_cell == 0
                    && self.appendix.get(&li.id()) == Some(&true)
                    && (is_external_entry(*li, say)
                        || self.referenced && links_only_elsewhere(*li, 80))
            })
            .collect();
        let mostly = elsewhere.iter().filter(|e| **e).count() * 2 >= entries.len();
        let mut items = Vec::new();
        for ((child, ce), elsewhere) in entries.into_iter().zip(elsewhere) {
            if elsewhere && mostly {
                flow.leave_out();
                continue;
            }
            self.note_place(ce);
            let mut f = Flow::default();
            self.flow_children(child, &mut f);
            let blocks = f.finish();
            if !blocks.is_empty() {
                items.push(blocks);
            }
        }
        if items.is_empty() {
            return None;
        }
        // Horizontal lists inside tables and infoboxes read best on one line.
        let horizontal = has_class(e, "hlist")
            || node
                .parent()
                .and_then(|p| element(&p).map(|pe| has_class(pe, "hlist")))
                .unwrap_or(false);
        if self.in_cell > 0 && horizontal {
            let mut run = Vec::new();
            for item in items {
                let mut part = Vec::new();
                flatten(item, &mut part);
                if part.is_empty() {
                    continue;
                }
                if !run.is_empty() {
                    run.push(Inline::Text(" · ".into()));
                }
                run.extend(part);
            }
            normalize(&mut run);
            return (!run.is_empty()).then_some(Block::Para(run));
        }
        Some(Block::List { kind, items })
    }

    fn definition_list(&mut self, node: NodeRef<'_, Node>) -> Option<Block> {
        let mut items = Vec::new();
        for (child, ce) in child_elements(node) {
            if is_chrome(ce) {
                continue;
            }
            self.note_place(ce);
            match ce.name() {
                "dt" => {
                    let mut run = Vec::new();
                    self.inline_children(child, &mut run);
                    normalize(&mut run);
                    if !run.is_empty() {
                        items.push(vec![Block::Para(vec![styled(Style::Bold, run)])]);
                    }
                }
                "dd" => {
                    let mut f = Flow::default();
                    self.flow_children(child, &mut f);
                    let blocks = f.finish();
                    if !blocks.is_empty() {
                        items.push(blocks);
                    }
                }
                _ => {}
            }
        }
        (!items.is_empty()).then_some(Block::List {
            kind: ListKind::Definition,
            items,
        })
    }

    fn table(&mut self, node: NodeRef<'_, Node>, e: &Element, flow: &mut Flow) {
        // A box of links to other websites ("External videos").
        if self.in_cell == 0 && self.referenced && is_external_links_table(node) {
            self.stats.citations_dropped += 1;
            flow.leave_out();
            return;
        }
        if has_class(e, "clade") {
            self.cladogram(node, Vec::new(), flow);
            return;
        }
        if has_class(e, "infobox") && self.infobox.is_none() && self.in_cell == 0 {
            let ib = self.infobox(node);
            if !ib.rows.is_empty() {
                self.infobox = Some(ib);
                flow.block(Block::InfoboxRef);
            }
            return;
        }
        if e.attr("role") == Some("presentation") {
            // A layout table: its cells are ordinary content.
            for row in rows(node) {
                if let Some(re) = element(&row) {
                    self.note_place(re);
                }
                for (cell, ce) in
                    child_elements(row).filter(|(_, ce)| matches!(ce.name(), "td" | "th"))
                {
                    self.note_place(ce);
                    self.flow_children(cell, flow);
                }
            }
            return;
        }
        if self.in_cell == 0 && !clades_in(node).is_empty() && self.cladogram_table(node, flow) {
            return;
        }
        let caption = child_elements(node)
            .find(|(_, ce)| ce.name() == "caption")
            .map(|(c, _)| {
                let mut run = Vec::new();
                self.inline_children(c, &mut run);
                normalize(&mut run);
                run
            });
        let table = self.data_table(node);
        if table.cells.is_empty() {
            return;
        }
        if self.in_cell > 0 {
            // Nested tables flatten: rows on their own lines, cells separated.
            let mut run = caption.unwrap_or_default();
            for (i, row) in table_rows(&table).into_iter().enumerate() {
                if i > 0 || !run.is_empty() {
                    run.push(Inline::Break);
                }
                for (j, cell) in row.into_iter().enumerate() {
                    if j > 0 {
                        run.push(Inline::Text(" · ".into()));
                    }
                    run.extend(cell.content.clone());
                }
            }
            flow.run.extend(run);
            return;
        }
        self.stats.tables += 1;
        self.tables.push(Table {
            caption: caption.unwrap_or_default(),
            ..table
        });
        flow.block(Block::TableRef(self.tables.len() as u32 - 1));
    }

    /// A cladogram (Template:Clade's nested `table.clade`s) as a tree in
    /// the text, or, inside a table cell or infobox, its leaves as a line.
    fn cladogram(&mut self, clade: NodeRef<'_, Node>, caption: Vec<Inline>, flow: &mut Flow) {
        let root = collapse_stems(self.clade_node(clade, 1));
        let tree = Tree { caption, root };
        if tree.root.children.is_empty() {
            return;
        }
        if self.in_cell > 0 {
            flow.run.extend(tree_as_line(tree));
            return;
        }
        self.stats.trees += 1;
        flow.block(Block::Tree(tree));
    }

    /// One `table.clade`: each branch is a row with the branch's label and
    /// the leaf or inner clade it leads to (spanning two rows), then a row
    /// with the text under the branch. Bars (`clade-bar`, labels placed
    /// beside groups of rows by position) are left out.
    fn clade_node(&mut self, clade: NodeRef<'_, Node>, depth: usize) -> TreeNode {
        let mut node = TreeNode::default();
        if depth >= MAX_TREE_DEPTH {
            // Deeper than readers draw: its leaves, on one line.
            let mut f = Flow::default();
            self.in_cell += 1;
            self.cladogram(clade, Vec::new(), &mut f);
            self.in_cell -= 1;
            flatten(f.finish(), &mut node.leaf);
            normalize(&mut node.leaf);
            return node;
        }
        for row in rows(clade) {
            if let Some(re) = element(&row) {
                self.note_place(re);
            }
            let mut label = None;
            for (cell, ce) in child_elements(row) {
                if !matches!(ce.name(), "td" | "th") {
                    continue;
                }
                self.note_place(ce);
                if has_class(ce, "clade-label") {
                    label = Some(self.clade_text(cell));
                } else if has_class(ce, "clade-leaf") || has_class(ce, "clade-leafR") {
                    let mut child = match clades_in(cell).first() {
                        Some(&sub) => self.clade_node(sub, depth + 1),
                        None => TreeNode {
                            leaf: self.clade_text(cell),
                            ..TreeNode::default()
                        },
                    };
                    child.label = label.take().unwrap_or_default();
                    node.children.push(collapse_stems(child));
                } else if has_class(ce, "clade-slabel") {
                    let sub = self.clade_text(cell);
                    if let Some(last) = node.children.last_mut()
                        && !sub.is_empty()
                    {
                        last.sublabel = sub;
                    }
                }
            }
        }
        node
    }

    fn clade_text(&mut self, cell: NodeRef<'_, Node>) -> Vec<Inline> {
        let mut run = Vec::new();
        self.in_cell += 1;
        self.inline_children(cell, &mut run);
        self.in_cell -= 1;
        normalize(&mut run);
        run
    }

    /// A table that frames cladograms (Template:Cladogram, a clade gallery,
    /// a collapsible box): each becomes a tree, and the table's other rows
    /// their caption. Where one row has a cell over each cell of
    /// cladograms, each captions the one under it. False, with nothing
    /// done, if no row holds a cladogram.
    fn cladogram_table(&mut self, node: NodeRef<'_, Node>, flow: &mut Flow) -> bool {
        // The cells holding cladograms, each with its own and the cells
        // beside it.
        let mut clade_cells: Vec<(Nodes, Nodes)> = Vec::new();
        let mut text_rows = Vec::new();
        for row in rows(node) {
            let cells: Vec<NodeRef<Node>> = child_elements(row)
                .filter(|(_, ce)| matches!(ce.name(), "td" | "th") && !is_chrome(ce))
                .map(|(c, _)| c)
                .collect();
            let here: Vec<Vec<NodeRef<Node>>> = cells.iter().map(|&c| clades_in(c)).collect();
            if here.iter().all(Vec::is_empty) {
                text_rows.push(cells);
            } else {
                // Text beside a cladogram (names of groups of its rows)
                // goes with it, in its caption.
                let beside: Vec<NodeRef<Node>> = cells
                    .iter()
                    .zip(&here)
                    .filter(|(_, clades)| clades.is_empty())
                    .map(|(&c, _)| c)
                    .collect();
                for (i, clades) in here.into_iter().filter(|c| !c.is_empty()).enumerate() {
                    let side = if i == 0 { beside.clone() } else { Vec::new() };
                    clade_cells.push((clades, side));
                }
            }
        }
        if clade_cells.is_empty() {
            return false;
        }
        let per_cell = clade_cells.len() > 1
            && text_rows.len() == 1
            && text_rows[0].len() == clade_cells.len();
        let mut captions: Vec<Vec<Inline>> = vec![Vec::new(); clade_cells.len()];
        if per_cell {
            for (i, &cell) in text_rows[0].iter().enumerate() {
                captions[i] = self.cell_inlines(cell);
            }
        } else {
            let mut run = Vec::new();
            for &cell in text_rows.iter().flatten() {
                let c = self.cell_inlines(cell);
                if c.is_empty() {
                    continue;
                }
                if !run.is_empty() {
                    run.push(Inline::Break);
                }
                run.extend(c);
            }
            normalize(&mut run);
            captions[0] = run;
        }
        for ((clades, beside), mut caption) in clade_cells.into_iter().zip(captions) {
            for cell in beside {
                let c = self.cell_inlines(cell);
                if c.is_empty() {
                    continue;
                }
                if !caption.is_empty() {
                    caption.push(Inline::Break);
                }
                caption.extend(c);
            }
            let mut caption = Some(caption);
            for clade in clades {
                self.cladogram(clade, caption.take().unwrap_or_default(), flow);
            }
        }
        true
    }

    fn data_table(&mut self, node: NodeRef<'_, Node>) -> Table {
        let rows = rows(node);
        let row_count = rows.len();
        let mut cells = Vec::new();
        // Occupancy grid to work out the column count, as a browser would.
        let mut taken: Vec<Vec<bool>> = vec![Vec::new(); row_count];
        let mut cols = 0usize;
        self.in_cell += 1;
        for (r, row) in rows.iter().enumerate() {
            // Rows are linked to as places, too (isotope tables, lists of
            // things in a table).
            if let Some(re) = element(row) {
                self.note_place(re);
            }
            let mut c = 0usize;
            for (cell, ce) in child_elements(*row) {
                if !matches!(ce.name(), "td" | "th") || is_chrome(ce) {
                    continue;
                }
                self.note_place(ce);
                let span = |name: &str| {
                    ce.attr(name)
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(1)
                        .clamp(1, 1000)
                };
                let colspan = span("colspan");
                let rowspan = span("rowspan").min(row_count - r);
                while taken[r].get(c).copied().unwrap_or(false) {
                    c += 1;
                }
                for row_taken in taken.iter_mut().skip(r).take(rowspan) {
                    if row_taken.len() < c + colspan {
                        row_taken.resize(c + colspan, false);
                    }
                    row_taken[c..c + colspan].iter_mut().for_each(|t| *t = true);
                }
                cols = cols.max(c + colspan);
                c += colspan;
                let mut content = self.cell_inlines(cell);
                if content.is_empty()
                    && let Some(sym) = verdict_class(ce)
                {
                    // A yes/no cell whose mark was a picture this ZIM lacks.
                    content.push(Inline::Text(sym.into()));
                }
                cells.push(Cell {
                    header: ce.name() == "th",
                    rowspan: rowspan as u32,
                    colspan: colspan as u32,
                    content,
                });
            }
        }
        self.in_cell -= 1;
        // Rows and columns with nothing in them add nothing on a small screen.
        if cells.iter().all(|c| c.content.is_empty()) {
            cells.clear();
        }
        Table {
            rows: row_count as u32,
            cols: cols as u32,
            flags: 0,
            cells,
            caption: Vec::new(),
        }
    }

    fn cell_inlines(&mut self, cell: NodeRef<'_, Node>) -> Vec<Inline> {
        let mut f = Flow::default();
        self.flow_children(cell, &mut f);
        let mut run = Vec::new();
        flatten(f.finish(), &mut run);
        normalize(&mut run);
        run
    }

    fn infobox(&mut self, node: NodeRef<'_, Node>) -> Infobox {
        let mut out = Vec::new();
        self.in_cell += 1;
        for (c, ce) in child_elements(node) {
            if ce.name() == "caption" {
                let mut run = Vec::new();
                self.inline_children(c, &mut run);
                normalize(&mut run);
                if !run.is_empty() {
                    out.push(InfoboxRow::Header(run));
                }
            }
        }
        for row in rows(node) {
            let cells: Vec<(NodeRef<Node>, &Element)> = child_elements(row)
                .filter(|(_, ce)| matches!(ce.name(), "td" | "th") && !is_chrome(ce))
                .collect();
            match cells.as_slice() {
                [] => {}
                [(cell, ce)] => {
                    if count_images(*cell) > 0
                        && (has_class(ce, "infobox-image")
                            || text_content(*cell).trim().len() < 200)
                    {
                        // An image row. Without the image (pictures off, or
                        // not in the ZIM) its caption means little.
                        if let Some((image, _)) = self.image(*cell, false) {
                            let caption = cell
                                .descendants()
                                .find(|d| {
                                    element(d).is_some_and(|de| has_class(de, "infobox-caption"))
                                })
                                .map(|c| {
                                    let mut run = Vec::new();
                                    self.inline_children(c, &mut run);
                                    normalize(&mut run);
                                    run
                                })
                                .unwrap_or_default();
                            out.push(InfoboxRow::Image { image, caption });
                        }
                        continue;
                    }
                    let content = self.cell_inlines(*cell);
                    if content.is_empty() {
                        continue;
                    }
                    let header = ce.name() == "th"
                        || [
                            "infobox-above",
                            "infobox-header",
                            "infobox-title",
                            "infobox-subheader",
                        ]
                        .iter()
                        .any(|c| has_class(ce, c));
                    out.push(if header {
                        InfoboxRow::Header(content)
                    } else {
                        InfoboxRow::Full(content)
                    });
                }
                [(label, _), values @ ..] => {
                    let label = self.cell_inlines(*label);
                    let mut value = Vec::new();
                    for (i, (v, _)) in values.iter().enumerate() {
                        let part = self.cell_inlines(*v);
                        if part.is_empty() {
                            continue;
                        }
                        if i > 0 && !value.is_empty() {
                            value.push(Inline::Text(" · ".into()));
                        }
                        value.extend(part);
                    }
                    match (label.is_empty(), value.is_empty()) {
                        (_, true) if label.is_empty() => {}
                        (false, false) => out.push(InfoboxRow::Field { label, value }),
                        (true, false) => out.push(InfoboxRow::Full(value)),
                        (false, true) => out.push(InfoboxRow::Header(label)),
                        (true, true) => {}
                    }
                }
            }
        }
        self.in_cell -= 1;
        for row in &mut out {
            if let InfoboxRow::Field { label, value } = row {
                // Taxoboxes write "Kingdom:"; the reader adds its own separator.
                // What was before the colon may be a break or a space.
                trim_trailing(label, ':');
                trim_end(label);
                if label.is_empty() {
                    *row = InfoboxRow::Full(std::mem::take(value));
                }
            }
        }
        // Section headers whose rows were all images or empty.
        let header = |r: Option<&InfoboxRow>| matches!(r, None | Some(InfoboxRow::Header(_)));
        let keep: Vec<bool> = (0..out.len())
            .map(|i| i == 0 || !header(out.get(i)) || !header(out.get(i + 1)))
            .collect();
        let rows = out
            .into_iter()
            .zip(keep)
            .filter(|(_, k)| *k)
            .map(|(r, _)| r)
            .collect();
        Infobox { rows }
    }

    fn inline_children(&mut self, node: NodeRef<'_, Node>, out: &mut Vec<Inline>) {
        for child in node.children() {
            self.inline_node(child, out);
        }
    }

    fn inline_node(&mut self, node: NodeRef<'_, Node>, out: &mut Vec<Inline>) {
        let e = match node.value() {
            Node::Text(t) => {
                out.push(Inline::Text(t.to_string()));
                return;
            }
            Node::Element(e) => e,
            _ => return,
        };
        if self.title_coordinates(node, e) {
            return;
        }
        if let Some(mark) = self.note_mark(node, e) {
            out.push(mark);
            return;
        }
        if is_chrome(e) {
            self.count_dropped(node, e);
            return;
        }
        self.note_place(e);
        let style = match e.name() {
            "b" | "strong" => Some(Style::Bold),
            "i" | "em" | "var" | "dfn" | "cite" => Some(Style::Italic),
            "sub" => Some(Style::Subscript),
            "sup" => Some(Style::Superscript),
            "code" | "kbd" | "samp" | "tt" => Some(Style::Monospace),
            _ => style_of(e),
        };
        match e.name() {
            "br" if !is_script_stack(node) => out.push(Inline::Break),
            "br" => {}
            "a" => self.link(node, e, out),
            "img" | "figure" => {
                if let Some(sym) = symbol_image(node) {
                    out.push(Inline::Text(sym.into()));
                } else if let Some((image, height)) = self.image(node, true) {
                    out.push(Inline::Icon { image, height });
                }
            }
            "math" => match self.formula(node, false) {
                Ok(f) => out.push(Inline::Math(f)),
                Err(run) => out.extend(run),
            },
            "span" if has_class(e, "mwe-math-element") => {
                match self.formula(node, is_display_math(e)) {
                    Ok(f) => out.push(Inline::Math(f)),
                    Err(run) => out.extend(run),
                }
            }
            "table" => {
                let mut f = Flow::default();
                self.in_cell += 1;
                self.table(node, e, &mut f);
                self.in_cell -= 1;
                if !out.is_empty() {
                    out.push(Inline::Break);
                }
                flatten(f.finish(), out);
            }
            "ul" | "ol" | "dl" => {
                let mut f = Flow::default();
                self.flow_node(node, &mut f);
                if !out.is_empty() {
                    out.push(Inline::Break);
                }
                flatten(f.finish(), out);
            }
            name => {
                if is_block_tag(name) && !out.is_empty() {
                    out.push(Inline::Break);
                }
                let mut inner = Vec::new();
                self.inline_children(node, &mut inner);
                match style {
                    Some(s) => out.push(Inline::Styled(s, inner)),
                    None => out.extend(inner),
                }
            }
        }
    }

    /// Where a link in a sidebar leads, if to another article in the
    /// archive.
    fn sidebar_target(&mut self, e: &Element) -> Option<(u32, Place)> {
        let internal = e
            .attr("rel")
            .is_some_and(|r| r.split_whitespace().any(|t| t == "mw:WikiLink"));
        if !internal || has_class(e, "mw-selflink") {
            return None;
        }
        let target = resolve_href(self.path, e.attr("href")?)?;
        let article = self.resolver.article(&target.path)?;
        if article == self.self_id {
            return None;
        }
        let place = match target.fragment {
            Some(f) => Place::Anchor(anchor_hash(&f)),
            None => self
                .resolver
                .anchor(&target.path)
                .map_or(Place::TOP, Place::Anchor),
        };
        Some((article, place))
    }

    /// A sidebar ("Part of a series on ..."): its title, and its links that
    /// lead to other articles here, grouped under its headings. Kept for
    /// the article's menu rather than in the text; one with fewer than two
    /// such links is left out.
    fn sidebar(&mut self, node: NodeRef<'_, Node>) {
        struct Walk {
            title: Vec<String>,
            groups: Vec<SidebarGroup>,
            seen: std::collections::HashSet<(u32, Place)>,
        }
        fn line(n: NodeRef<'_, Node>) -> String {
            xwa_format::content::tidy_line(&text_content(n)).into_owned()
        }
        fn walk(cx: &mut Cx<'_>, n: NodeRef<'_, Node>, w: &mut Walk) {
            for c in n.children() {
                let Some(e) = element(&c) else { continue };
                if has_class(e, "sidebar-navbar")
                    || has_class(e, "navbar")
                    || has_class(e, "sidebar-image")
                    || has_class(e, "sidebar-top-image")
                    || (is_chrome(e) && !is_sidebar(e))
                {
                    continue;
                }
                let title = [
                    "sidebar-pretitle",
                    "sidebar-pretitle-with-top-image",
                    "sidebar-title",
                    "sidebar-title-with-pretitle",
                    "sidebar-outer-title",
                    "sidebar-person-title",
                ]
                .iter()
                .any(|k| has_class(e, k));
                if title {
                    let t = line(c);
                    if !t.is_empty() {
                        w.title.push(t);
                    }
                } else if has_class(e, "sidebar-heading") || has_class(e, "sidebar-list-title") {
                    w.groups.push(SidebarGroup {
                        heading: line(c),
                        links: Vec::new(),
                    });
                } else if e.name() == "a" {
                    if let Some((article, place)) = cx.sidebar_target(e) {
                        let label = line(c);
                        if !label.is_empty() && w.seen.insert((article, place)) {
                            w.groups.last_mut().unwrap().links.push(SidebarLink {
                                label,
                                article,
                                place,
                            });
                        }
                    }
                    continue;
                }
                walk(cx, c, w);
            }
        }
        let mut w = Walk {
            title: Vec::new(),
            groups: vec![SidebarGroup::default()],
            seen: Default::default(),
        };
        // A link in the title (the series' main article) comes first.
        walk(self, node, &mut w);
        w.groups.retain(|g| !g.links.is_empty());
        let links: usize = w.groups.iter().map(|g| g.links.len()).sum();
        if links < 2 {
            return;
        }
        let mut title = w.title.join(" ");
        if title.is_empty() {
            title = "Related articles".to_string();
        }
        let sidebar = Sidebar {
            title,
            groups: w.groups,
        };
        // Some pages place the same sidebar twice.
        if self.sidebars.contains(&sidebar) {
            return;
        }
        self.stats.sidebars += 1;
        self.stats.sidebar_links += links as u64;
        self.sidebars.push(sidebar);
    }

    fn link(&mut self, node: NodeRef<'_, Node>, e: &Element, out: &mut Vec<Inline>) {
        let mut content = Vec::new();
        self.inline_children(node, &mut content);
        let internal = e
            .attr("rel")
            .is_some_and(|r| r.split_whitespace().any(|t| t == "mw:WikiLink"))
            || (!has_class(e, "external") && e.attr("rel").is_none());
        let target = match e.attr("href") {
            Some(href) if internal && !has_class(e, "mw-selflink") => resolve_href(self.path, href),
            _ => None,
        };
        let Some(target) = target else {
            out.extend(content);
            return;
        };
        self.stats.links += 1;
        let Some(article) = self.resolver.article(&target.path) else {
            self.stats.unresolved_links += 1;
            out.extend(content);
            return;
        };
        // A place in the target: named in the link, or by the redirect the
        // link goes through.
        let anchor = match target.fragment {
            Some(f) => Some(anchor_hash(&f)),
            None => self.resolver.anchor(&target.path),
        };
        let place = match anchor {
            Some(hash) if article == self.self_id => {
                self.pending.push(hash);
                Place::Section(PENDING + self.pending.len() as u32 - 1)
            }
            Some(hash) => Place::Anchor(hash),
            None => Place::TOP,
        };
        out.push(Inline::Link {
            article,
            place,
            content,
        });
    }

    /// A formula as text, from its MathML; LaTeX source if there is none.
    /// A formula: drawn from its LaTeX source when possible, else as text
    /// from its MathML (or the LaTeX itself if there is no MathML).
    fn formula(&mut self, node: NodeRef<'_, Node>, display: bool) -> Result<Formula, Vec<Inline>> {
        self.stats.formulas += 1;
        let math = node
            .descendants()
            .find(|d| element(d).is_some_and(|e| e.name() == "math"));
        let tex = math
            .and_then(|m| element(&m).and_then(|e| e.attr("alttext")))
            .or_else(|| {
                node.descendants().find_map(|d| {
                    element(&d)
                        .filter(|e| e.name() == "img")
                        .and_then(|e| e.attr("alt"))
                })
            })
            .map(str::trim);
        if let Some(f) = tex.and_then(|t| self.resolver.formula(t, display)) {
            self.stats.formulas_drawn += 1;
            return Ok(f);
        }
        let mut run = math
            .map(|m| mathml::to_inlines(m, display))
            .unwrap_or_default();
        if run.is_empty()
            && let Some(tex) = tex
        {
            let tex = tex
                .strip_prefix("{\\displaystyle")
                .and_then(|t| t.strip_suffix('}'))
                .unwrap_or(tex);
            run.push(Inline::Text(tex.trim().to_string()));
        }
        Err(run)
    }
}

/// `style` around `run`, without nesting the same style inside.
fn styled(style: Style, run: Vec<Inline>) -> Inline {
    fn unwrap(list: Vec<Inline>, style: Style) -> Vec<Inline> {
        let mut out = Vec::with_capacity(list.len());
        for i in list {
            match i {
                Inline::Styled(s, c) if s == style => out.extend(unwrap(c, style)),
                Inline::Styled(s, c) => out.push(Inline::Styled(s, unwrap(c, style))),
                Inline::Link {
                    article,
                    place,
                    content,
                } => out.push(Inline::Link {
                    article,
                    place,
                    content: unwrap(content, style),
                }),
                other => out.push(other),
            }
        }
        out
    }
    let mut inner = unwrap(run, style);
    merge_text(&mut inner);
    Inline::Styled(style, inner)
}

/// A `<br>` between a superscript and a subscript stacks them (chemical
/// formula templates); it is not a line break.
fn is_script_stack(br: NodeRef<'_, Node>) -> bool {
    let Some(parent) = br.parent() else {
        return false;
    };
    let names: Vec<&str> = child_elements(parent).map(|(_, e)| e.name()).collect();
    names.contains(&"sup")
        && names.contains(&"sub")
        && names.iter().all(|n| matches!(*n, "sup" | "sub" | "br"))
}

/// Removes a trailing `c` (and spaces) from the end of a run.
fn trim_trailing(run: &mut Vec<Inline>, c: char) {
    match run.last_mut() {
        Some(Inline::Text(t)) => {
            let trimmed = t.trim_end().trim_end_matches(c).trim_end().len();
            t.truncate(trimmed);
            if t.is_empty() {
                run.pop();
            }
        }
        Some(Inline::Styled(_, inner)) | Some(Inline::Link { content: inner, .. }) => {
            trim_trailing(inner, c);
            if inner.is_empty() {
                run.pop();
            }
        }
        _ => {}
    }
}

/// Table rows that belong to this table (not to tables nested in its cells).
type Nodes<'a> = Vec<NodeRef<'a, Node>>;

/// Trees deeper than this become a line of their leaves at that depth
/// (the format allows 64 levels; Wikipedia's deepest seen is 24).
const MAX_TREE_DEPTH: usize = 48;

/// The outermost cladograms (`table.clade`) inside `node`, but not inside
/// another table of its own: those belong to that table.
fn clades_in(node: NodeRef<'_, Node>) -> Vec<NodeRef<'_, Node>> {
    let mut out = Vec::new();
    fn walk<'a>(n: NodeRef<'a, Node>, out: &mut Vec<NodeRef<'a, Node>>) {
        for c in n.children() {
            match element(&c) {
                Some(e) if e.name() == "table" => {
                    if has_class(e, "clade") {
                        out.push(c);
                    }
                }
                Some(e) if is_chrome(e) => {}
                Some(_) => walk(c, out),
                None => {}
            }
        }
    }
    walk(node, &mut out);
    out
}

fn rows(table: NodeRef<'_, Node>) -> Vec<NodeRef<'_, Node>> {
    let mut out = Vec::new();
    for (c, ce) in child_elements(table) {
        match ce.name() {
            "tr" if !is_chrome(ce) => out.push(c),
            "thead" | "tbody" | "tfoot" => out.extend(
                child_elements(c)
                    .filter(|(_, re)| re.name() == "tr" && !is_chrome(re))
                    .map(|(r, _)| r),
            ),
            _ => {}
        }
    }
    out
}

fn count_images(node: NodeRef<'_, Node>) -> u64 {
    node.descendants()
        .filter(|d| {
            element(d).is_some_and(|e| {
                e.name() == "img" && !e.classes().any(|c| c.starts_with("mwe-math-fallback"))
            })
        })
        .count() as u64
}

/// A list whose every item is a citation, or a link to another website in
/// the appendix: a bibliography or an "External links" section. Before the
/// list of references, a list of such links goes only from a section of
/// nothing else ("Weblinks"): next to other content, it is the article's
/// own ("Distilleries" by "Wineries" and "Restaurants").
fn is_link_or_citation_list(list: NodeRef<'_, Node>, appendix: &HashMap<NodeId, bool>) -> bool {
    let mut items = 0;
    let mut alone: Option<bool> = None;
    for (li, le) in child_elements(list) {
        if le.name() != "li" {
            continue;
        }
        items += 1;
        let (citation, elsewhere) = entry_links(li);
        let goes = citation
            || elsewhere
                && match appendix.get(&li.id()) {
                    Some(true) => true,
                    Some(false) => *alone.get_or_insert_with(|| in_section_of_links(list)),
                    None => false,
                };
        if !goes {
            return false;
        }
    }
    items > 0
}

/// Whether a list entry is a citation, and whether its links all go to
/// other websites. Its own: those of entries under it are theirs (a
/// quote's source in Wikiquote).
fn entry_links(li: NodeRef<'_, Node>) -> (bool, bool) {
    let mut citation = false;
    let mut external = false;
    let mut internal = false;
    let own = |d: &NodeRef<'_, Node>| {
        !d.ancestors()
            .take_while(|a| a.id() != li.id())
            .any(|a| element(&a).is_some_and(|e| matches!(e.name(), "ul" | "ol" | "dl")))
    };
    for d in li.descendants().filter(own) {
        let Some(e) = element(&d) else { continue };
        match e.name() {
            "cite" => citation = true,
            "span" if has_class(e, "citation") => citation = true,
            // An article, of this wiki or of another language's or
            // project's (class `extiw`, though also `external`).
            "a" if e.attr("rel").is_some_and(|r| r.contains("mw:WikiLink"))
                || has_class(e, "extiw") =>
            {
                internal = true
            }
            "a" if has_class(e, "external") && !introduced(d, li) => external = true,
            _ => {}
        }
    }
    (citation, external && !internal)
}

/// Whether the section `list` is in (Parsoid's `section`; else its parent)
/// holds only lists of links, their labels and page furniture.
fn in_section_of_links(list: NodeRef<'_, Node>) -> bool {
    let section = list
        .ancestors()
        .find(|a| element(a).is_some_and(|e| e.name() == "section"))
        .or_else(|| list.parent());
    section.is_some_and(only_links)
}

fn only_links(node: NodeRef<'_, Node>) -> bool {
    node.children().all(|c| match c.value() {
        Node::Text(t) => t.trim().is_empty(),
        Node::Element(e) => {
            if is_chrome(e)
                || e.name() == "section"
                || heading_level(e.name()).is_some()
                || has_class(e, "mw-heading")
                || (shown_chars(c) == 0 && count_images(c) == 0)
            {
                return true;
            }
            // A line about another site ("Commons: Palladium – Album mit
            // Bildern"): its links all go elsewhere.
            if matches!(e.name(), "p" | "div" | "span") && shown_chars(c) <= 200 {
                let links: Vec<_> = c
                    .descendants()
                    .filter_map(|d| element(&d).filter(|a| a.name() == "a"))
                    .collect();
                let article = |a: &&Element| {
                    a.attr("rel")
                        .is_some_and(|r| r.split_whitespace().any(|t| t == "mw:WikiLink"))
                };
                if !links.is_empty()
                    && !links.iter().any(article)
                    && links.iter().any(|a| has_class(a, "external"))
                {
                    return true;
                }
            }
            match e.name() {
                "ul" | "ol" => {
                    child_elements(c)
                        .filter(|(_, le)| le.name() == "li")
                        .all(|(li, _)| {
                            let (citation, elsewhere) = entry_links(li);
                            citation || elsewhere
                        })
                }
                // A label: a short line of bold text.
                "p" => {
                    shown_chars(c) <= 120
                        && c.descendants().all(|d| match d.value() {
                            Node::Text(t) => {
                                t.trim().is_empty()
                                    || d.ancestors().take_while(|a| a.id() != c.id()).any(|a| {
                                        element(&a)
                                            .is_some_and(|e| matches!(e.name(), "b" | "strong"))
                                    })
                            }
                            _ => true,
                        })
                }
                "dl" => child_elements(c).all(|(_, de)| de.name() == "dt"),
                "div" => only_links(c),
                _ => false,
            }
        }
        _ => true,
    })
}

/// Cells grouped by the row their top-left corner is in.
fn table_rows(t: &Table) -> Vec<Vec<&Cell>> {
    let cols = t.cols.max(1) as usize;
    let mut taken: Vec<Vec<bool>> = Vec::new();
    let mut rows: Vec<Vec<&Cell>> = Vec::new();
    let (mut r, mut c) = (0usize, 0usize);
    for cell in &t.cells {
        loop {
            if taken.len() <= r {
                taken.push(vec![false; cols]);
            }
            if c >= cols {
                r += 1;
                c = 0;
            } else if taken[r][c] {
                c += 1;
            } else {
                break;
            }
        }
        while rows.len() <= r {
            rows.push(Vec::new());
        }
        rows[r].push(cell);
        for dr in 0..cell.rowspan.max(1) as usize {
            while taken.len() <= r + dr {
                taken.push(vec![false; cols]);
            }
            for dc in 0..cell.colspan.max(1) as usize {
                if c + dc < cols {
                    taken[r + dr][c + dc] = true;
                }
            }
        }
        c += cell.colspan.max(1) as usize;
    }
    rows
}

/// A node that only leads on to one other, with no text under its branch,
/// draws the same as that one with their labels together: merged, so
/// readers draw no bare stems. Labels are kept: two stay apart.
fn collapse_stems(mut n: TreeNode) -> TreeNode {
    while n.sublabel.is_empty()
        && n.children.len() == 1
        && (n.label.is_empty() || n.children[0].label.is_empty())
    {
        let mut only = n.children.pop().unwrap();
        if only.label.is_empty() {
            only.label = std::mem::take(&mut n.label);
        }
        n = only;
    }
    n
}

/// A tree where only a line of text can go: its caption, then its
/// leaves.
fn tree_as_line(tree: Tree) -> Vec<Inline> {
    fn leaves(n: TreeNode, out: &mut Vec<Vec<Inline>>) {
        if n.children.is_empty() {
            if !n.leaf.is_empty() {
                out.push(n.leaf);
            }
        } else {
            n.children.into_iter().for_each(|c| leaves(c, out));
        }
    }
    let mut list = Vec::new();
    leaves(tree.root, &mut list);
    let mut run = tree.caption;
    for (i, leaf) in list.into_iter().enumerate() {
        if i > 0 {
            run.push(Inline::Text(" · ".into()));
        } else if !run.is_empty() {
            run.push(Inline::Break);
        }
        run.extend(leaf);
    }
    run
}

/// Blocks as one inline run, for table cells and infobox values.
fn flatten(blocks: Vec<Block>, out: &mut Vec<Inline>) {
    for b in blocks {
        let start = out.len();
        let sep = |out: &mut Vec<Inline>| {
            if !out.is_empty() && !matches!(out.last(), Some(Inline::Break)) {
                out.push(Inline::Break);
            }
        };
        match b {
            Block::Para(run)
            | Block::Heading { content: run, .. }
            | Block::Figure { caption: run, .. } => {
                sep(out);
                out.extend(run);
            }
            Block::List { kind, items } => {
                let single = items.len() == 1;
                for (i, item) in items.into_iter().enumerate() {
                    let mut text = Vec::new();
                    flatten(item, &mut text);
                    if text.is_empty() {
                        continue;
                    }
                    sep(out);
                    match kind {
                        _ if single => {}
                        ListKind::Number => out.push(Inline::Text(format!("{}. ", i + 1))),
                        ListKind::Bullet => out.push(Inline::Text("• ".into())),
                        ListKind::Definition => {}
                    }
                    out.extend(text);
                }
            }
            Block::Quote(inner) => {
                sep(out);
                flatten(inner, out);
            }
            Block::Pre(t) => {
                sep(out);
                out.push(Inline::Styled(Style::Monospace, vec![Inline::Text(t)]));
            }
            Block::MathBlock(f) => {
                sep(out);
                out.push(Inline::Math(f));
            }
            Block::Tree(t) => {
                sep(out);
                out.extend(tree_as_line(t));
            }
            Block::Rule | Block::TableRef(_) | Block::InfoboxRef | Block::Gallery(_) => {}
        }
        if out.len() == start + 1 && matches!(out.last(), Some(Inline::Break)) {
            out.pop();
        }
    }
}

/// Collapses whitespace the way a browser does, merges adjacent text,
/// drops empty styles and links, and trims the ends of the run.
fn normalize(run: &mut Vec<Inline>) {
    fn walk(list: &mut Vec<Inline>, prev_space: &mut bool) {
        let mut out: Vec<Inline> = Vec::with_capacity(list.len());
        for mut item in list.drain(..) {
            match &mut item {
                Inline::Text(t) => {
                    let mut s = String::with_capacity(t.len());
                    // Word joiners and byte-order marks are invisible but
                    // may draw as boxes in a device font; control characters
                    // other than white space mean nothing in text.
                    let shown = |c: &char| {
                        !matches!(c, '\u{2060}' | '\u{feff}')
                            && (c.is_whitespace() || !c.is_control())
                    };
                    for c in t.chars().filter(shown) {
                        if c.is_whitespace() && !is_no_break_space(c) {
                            if !*prev_space {
                                s.push(' ');
                                *prev_space = true;
                            }
                        } else {
                            s.push(c);
                            *prev_space = false;
                        }
                    }
                    if s.is_empty() {
                        continue;
                    }
                    if let Some(Inline::Text(p)) = out.last_mut() {
                        p.push_str(&s);
                        continue;
                    }
                    *t = s;
                }
                Inline::Styled(style, c) => {
                    let space_before = *prev_space;
                    walk(c, prev_space);
                    if c.is_empty() {
                        continue;
                    }
                    // A style around nothing but (non-breaking) spaces, such
                    // as a superscript that held an icon or a coloured key
                    // of `&nbsp;`, is one space, and only where the text
                    // before it does not already end in one (or the run
                    // starts: `prev_space` begins true).
                    if c.iter()
                        .all(|i| matches!(i, Inline::Text(t) if t.chars().all(char::is_whitespace)))
                    {
                        if !space_before {
                            match out.last_mut() {
                                Some(Inline::Text(t)) => t.push(' '),
                                _ => out.push(Inline::Text(" ".into())),
                            }
                        }
                        *prev_space = true;
                        continue;
                    }
                    // Adjacent runs in the same style become one ("d" "s" -> "ds").
                    if let Some(Inline::Styled(prev, pc)) = out.last_mut()
                        && prev == style
                    {
                        let mut merged = std::mem::take(pc);
                        merged.append(c);
                        merge_text(&mut merged);
                        *pc = merged;
                        continue;
                    }
                }
                Inline::Link { content: c, .. } => {
                    walk(c, prev_space);
                    if c.is_empty() {
                        continue;
                    }
                }
                Inline::Break => {
                    trim_end(&mut out);
                    if out.is_empty() || matches!(out.last(), Some(Inline::Break)) {
                        continue;
                    }
                    *prev_space = true;
                }
                Inline::Math(_) | Inline::Icon { .. } | Inline::NoteRef(_) => *prev_space = false,
            }
            out.push(item);
        }
        *list = out;
    }
    let mut prev_space = true;
    walk(run, &mut prev_space);
    trim_end(run);
    nfc(run);
}

/// Puts every text in NFC (spec 7.3).
fn nfc(run: &mut [Inline]) {
    for i in run {
        match i {
            Inline::Text(t) if !is_nfc(t) => *t = t.nfc().collect(),
            Inline::Styled(_, c) | Inline::Link { content: c, .. } => nfc(c),
            _ => {}
        }
    }
}

/// Joins adjacent text items (after a merge of two styled runs).
fn merge_text(list: &mut Vec<Inline>) {
    let mut out: Vec<Inline> = Vec::with_capacity(list.len());
    for item in list.drain(..) {
        if let (Some(Inline::Text(p)), Inline::Text(t)) = (out.last_mut(), &item) {
            p.push_str(t);
            continue;
        }
        out.push(item);
    }
    *list = out;
}

/// Removes trailing spaces and breaks, at any depth.
fn trim_end(list: &mut Vec<Inline>) {
    loop {
        match list.last_mut() {
            Some(Inline::Break) => {
                list.pop();
            }
            Some(Inline::Text(t)) => {
                let trimmed = t.trim_end_matches(' ').len();
                t.truncate(trimmed);
                if t.is_empty() {
                    list.pop();
                } else {
                    return;
                }
            }
            Some(Inline::Styled(_, c)) | Some(Inline::Link { content: c, .. }) => {
                trim_end(c);
                if c.is_empty() {
                    list.pop();
                } else {
                    return;
                }
            }
            _ => return,
        }
    }
}

/// A short line of bold text alone, or one indented: a label for what
/// follows rather than content.
fn is_label(b: &Block) -> bool {
    // Bold, and naming no article: a bold line with a link ("3. Grignard
    // reaction") is content.
    fn bold_only(run: &[Inline]) -> bool {
        fn no_link(run: &[Inline]) -> bool {
            run.iter().all(|i| match i {
                Inline::Link { .. } => false,
                Inline::Styled(_, c) => no_link(c),
                _ => true,
            })
        }
        run.iter().all(|i| match i {
            Inline::Styled(Style::Bold, c) => no_link(c),
            Inline::Text(t) => t.trim().is_empty(),
            _ => false,
        })
    }
    match b {
        // A sentence ("The island is closed to non-resort guests.") is
        // content.
        Block::Para(run) => {
            let text = plain_text(run);
            let text = text.trim();
            bold_only(run)
                && run.iter().any(|i| !matches!(i, Inline::Text(_)))
                && text.chars().count() <= 120
                && !text.ends_with(['.', '!', '?', '。', '！', '？', '؟', '।'])
        }
        Block::Quote(inner) => inner.len() == 1 && is_label(&inner[0]),
        // Terms of a definition list with no definitions.
        Block::List {
            kind: ListKind::Definition,
            items,
        } => items.iter().all(|i| i.len() == 1 && is_label(&i[0])),
        _ => false,
    }
}

/// Drops headings with nothing under them before the next heading of the
/// same or a higher level. Also gives, for each heading before (in order),
/// its section number after: its own, or the one it now falls in.
fn drop_empty_headings(
    blocks: Vec<Block>,
    anchors: Vec<Option<String>>,
    left_out: &[usize],
) -> (Vec<Block>, Vec<Option<String>>, Vec<u32>) {
    let level = |b: &Block| match b {
        Block::Heading { level, .. } => Some(*level),
        _ => None,
    };
    // A heading is kept when something other than headings follows it
    // before the next heading of its level or above. When something was left
    // out there, labels don't count: they are what is left of a section
    // whose lists went ("Citations", "Books"), and go with it. A section of
    // only a bold line, with nothing left out, keeps it (an event's title).
    let mut keep: Vec<bool> = (0..blocks.len())
        .map(|i| match level(&blocks[i]) {
            None => true,
            Some(l) => {
                let end = blocks[i + 1..]
                    .iter()
                    .position(|b| level(b).is_some_and(|n| n <= l))
                    .map_or(blocks.len(), |n| i + 1 + n);
                let lost = left_out.iter().any(|&d| d > i && d <= end);
                blocks[i + 1..end]
                    .iter()
                    .any(|b| level(b).is_none() && !(lost && is_label(b)))
            }
        })
        .collect();
    // Labels go with their dropped heading, and a label whose list was
    // left out goes when no content follows it ("Digital editions" before
    // "Exhibitions").
    let mut dropped = false;
    for i in 0..blocks.len() {
        match level(&blocks[i]) {
            Some(_) => dropped = !keep[i],
            None if is_label(&blocks[i]) => {
                let bare = left_out.contains(&(i + 1))
                    && blocks
                        .get(i + 1)
                        .is_none_or(|b| level(b).is_some() || is_label(b));
                if dropped || bare {
                    keep[i] = false;
                }
            }
            None => {}
        }
    }
    let mut sections = Vec::new();
    let mut n = 0;
    for (b, k) in blocks.iter().zip(&keep) {
        if level(b).is_some() {
            n += *k as u32;
            sections.push(n);
        }
    }
    let (blocks, anchors) = blocks
        .into_iter()
        .zip(anchors)
        .zip(keep)
        .filter(|(_, k)| *k)
        .map(|(ba, _)| ba)
        .unzip();
    (blocks, anchors, sections)
}

/// Calls `f` on every formula in the article.
pub fn for_each_formula_mut(a: &mut Article, f: &mut impl FnMut(&mut Formula)) {
    fn inlines(list: &mut [Inline], f: &mut impl FnMut(&mut Formula)) {
        for i in list {
            match i {
                Inline::Math(x) => f(x),
                Inline::Styled(_, c) | Inline::Link { content: c, .. } => inlines(c, f),
                Inline::Text(_) | Inline::Icon { .. } | Inline::Break | Inline::NoteRef(_) => {}
            }
        }
    }
    fn blocks(list: &mut [Block], f: &mut impl FnMut(&mut Formula)) {
        for b in list {
            match b {
                Block::Para(c)
                | Block::Heading { content: c, .. }
                | Block::Figure { caption: c, .. } => inlines(c, f),
                Block::Gallery(items) => items.iter_mut().for_each(|(_, c)| inlines(c, f)),
                Block::Tree(t) => t.for_each_run_mut(&mut |c| inlines(c, f)),
                Block::List { items, .. } => items.iter_mut().for_each(|i| blocks(i, f)),
                Block::Quote(inner) => blocks(inner, f),
                Block::MathBlock(x) => f(x),
                Block::Pre(_) | Block::Rule | Block::TableRef(_) | Block::InfoboxRef => {}
            }
        }
    }
    blocks(&mut a.body, f);
    for t in &mut a.tables {
        t.cells.iter_mut().for_each(|c| inlines(&mut c.content, f));
        inlines(&mut t.caption, f);
    }
    if let Some(ib) = &mut a.infobox {
        for row in &mut ib.rows {
            match row {
                InfoboxRow::Header(c)
                | InfoboxRow::Full(c)
                | InfoboxRow::Image { caption: c, .. } => inlines(c, f),
                InfoboxRow::Field { label, value } => {
                    inlines(label, f);
                    inlines(value, f);
                }
            }
        }
    }
}

/// Calls `f` on every image id in the article.
pub fn for_each_image_mut(a: &mut Article, f: &mut impl FnMut(&mut u32)) {
    fn formula(x: &mut xwa_format::content::Formula, f: &mut impl FnMut(&mut u32)) {
        if let Some(i) = &mut x.fallback_image {
            f(i);
        }
    }
    fn inlines(list: &mut [Inline], f: &mut impl FnMut(&mut u32)) {
        for i in list {
            match i {
                Inline::Icon { image, .. } => f(image),
                Inline::Math(x) => formula(x, f),
                Inline::Styled(_, c) | Inline::Link { content: c, .. } => inlines(c, f),
                Inline::Text(_) | Inline::Break | Inline::NoteRef(_) => {}
            }
        }
    }
    fn blocks(list: &mut [Block], f: &mut impl FnMut(&mut u32)) {
        for b in list {
            match b {
                Block::Para(c) | Block::Heading { content: c, .. } => inlines(c, f),
                Block::Figure { image, caption } => {
                    f(image);
                    inlines(caption, f);
                }
                Block::Gallery(items) => {
                    for (image, caption) in items {
                        f(image);
                        inlines(caption, f);
                    }
                }
                Block::Tree(t) => t.for_each_run_mut(&mut |c| inlines(c, f)),
                Block::List { items, .. } => items.iter_mut().for_each(|i| blocks(i, f)),
                Block::Quote(inner) => blocks(inner, f),
                Block::MathBlock(x) => formula(x, f),
                Block::Pre(_) | Block::Rule | Block::TableRef(_) | Block::InfoboxRef => {}
            }
        }
    }
    blocks(&mut a.body, f);
    for t in &mut a.tables {
        t.cells.iter_mut().for_each(|c| inlines(&mut c.content, f));
        inlines(&mut t.caption, f);
    }
    if let Some(ib) = &mut a.infobox {
        for row in &mut ib.rows {
            match row {
                InfoboxRow::Image { image, caption } => {
                    f(image);
                    inlines(caption, f);
                }
                InfoboxRow::Header(c) | InfoboxRow::Full(c) => inlines(c, f),
                InfoboxRow::Field { label, value } => {
                    inlines(label, f);
                    inlines(value, f);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Map(HashMap<&'static str, u32>);

    impl Resolver for Map {
        fn article(&self, path: &str) -> Option<u32> {
            self.0.get(path).copied()
        }

        // "Frog_call" redirects to Geometry#Call, "Here" to Self#Proofs.
        fn anchor(&self, path: &str) -> Option<u32> {
            match path {
                "Frog_call" => Some(anchor_hash("Call")),
                "Here" => Some(anchor_hash("Proofs")),
                _ => None,
            }
        }
    }

    fn run(body: &str) -> Extracted {
        let html = format!(
            "<!DOCTYPE html><html><head><title>T</title></head><body><div id=\"mw-content-text\">\
             <div class=\"mw-parser-output\">{body}</div></div><div id=\"catlinks\">Categories: X</div></body></html>"
        );
        let map = Map(HashMap::from([
            ("Mathematics", 3),
            ("Euclid's_Elements", 4),
            ("Self", 0),
            ("Geometry", 5),
            ("Frog_call", 5),
            ("Here", 0),
        ]));
        extract(&html, "Self", "Self", 0, &map)
    }

    fn text(s: &str) -> Inline {
        Inline::Text(s.to_string())
    }

    #[test]
    fn sidebars_keep_their_links_for_the_menu() {
        let sidebar = r#"<table class="sidebar nomobile nowraplinks" role="navigation"><tbody>
            <tr><td class="sidebar-pretitle">Part of a series on</td></tr>
            <tr><th class="sidebar-title-with-pretitle"><a rel="mw:WikiLink" href="Mathematics">Mathematics</a></th></tr>
            <tr><td class="sidebar-image"><a rel="mw:WikiLink" href="Euclid's_Elements"><img src="./_assets_/x/logo.png"></a></td></tr>
            <tr><td class="sidebar-content hlist"><ul>
              <li><a rel="mw:WikiLink" href="Geometry">Geometry</a></li>
              <li>Topology</li>
              <li><a class="mw-selflink selflink" rel="mw:WikiLink" href="Self">Self</a></li>
              <li><a rel="mw:WikiLink" href="Missing">Missing</a></li></ul></td></tr>
            <tr><th class="sidebar-heading">Calls</th></tr>
            <tr><td class="sidebar-content"><div class="sidebar-list"><div class="sidebar-list-title">More  calls</div>
              <div class="sidebar-list-content"><a rel="mw:WikiLink" href="Frog_call">Frog call</a> ·
              <a rel="mw:WikiLink" href="Geometry">Geometry again</a></div></div></td></tr>
            <tr><td class="sidebar-navbar"><a rel="mw:WikiLink" href="Mathematics">v</a></td></tr>
            </tbody></table>"#;
        let thin = r#"<table class="sidebar"><tr><th class="sidebar-title">Thin</th></tr>
            <tr><td class="sidebar-content"><a rel="mw:WikiLink" href="Geometry">Only one</a></td></tr></table>"#;
        let x = run(&format!("{sidebar}<p>Body.</p>{sidebar}{thin}"));
        assert_eq!(x.article.body, vec![Block::Para(vec![text("Body.")])]);
        // Once, though the page has it twice; the one with a single link
        // is left out.
        assert_eq!(
            x.article.sidebars,
            vec![Sidebar {
                title: "Part of a series on Mathematics".into(),
                groups: vec![
                    SidebarGroup {
                        heading: String::new(),
                        links: vec![
                            SidebarLink {
                                label: "Mathematics".into(),
                                article: 3,
                                place: Place::TOP
                            },
                            SidebarLink {
                                label: "Geometry".into(),
                                article: 5,
                                place: Place::TOP
                            },
                        ]
                    },
                    SidebarGroup {
                        heading: "More calls".into(),
                        links: vec![SidebarLink {
                            label: "Frog call".into(),
                            article: 5,
                            place: Place::Anchor(anchor_hash("Call"))
                        }]
                    },
                ]
            }]
        );
        assert_eq!((x.stats.sidebars, x.stats.sidebar_links), (1, 3));
        assert!(xwa_format::content::text_problems(&x.article).is_empty());
    }

    #[test]
    fn a_style_holding_only_spaces_is_one_space_at_most() {
        // From English Wikipedia: each made two spaces, or a leading one.
        let cases = [
            (
                "<p>Iela <i>&nbsp;</i>(Latvian National Theatre)</p>",
                "Iela (Latvian National Theatre)",
            ),
            ("<p>Iela<i>&nbsp;</i>(Latvian)</p>", "Iela (Latvian)"),
            (
                "<p>difference; <b>&nbsp;&nbsp;</b> – Qualified</p>",
                "difference; – Qualified",
            ),
            (
                "<p>Won <sup>&nbsp;</sup><sup>&nbsp;</sup>Lost</p>",
                "Won Lost",
            ),
        ];
        for (body, flat) in cases {
            let x = run(body);
            assert_eq!(x.article.body, [Block::Para(vec![text(flat)])], "{body}");
        }
        // After a break, at the start of a link, at the start of the run.
        for body in [
            "<p>Advanced<br><i>&nbsp;</i> Won</p>",
            "<p><a href=\"./Mathematics\"><b>&nbsp;</b></a> U.S. Patent</p>",
            "<p><i>&nbsp;</i>U.S. Patent</p>",
        ] {
            let x = run(body);
            let problems = xwa_format::content::text_problems(&x.article);
            assert!(problems.is_empty(), "{body}: {problems:?}");
        }
    }

    #[test]
    fn paragraphs_links_and_styles() {
        let x = run(
            r##"<section data-mw-section-id="0"><p>In  <a rel="mw:WikiLink" href="Mathematics">mathematics</a>,
            the <b>theorem</b> of <a rel="mw:WikiLink" href="./Euclid%27s_Elements#Book_I"><i>Euclid</i></a> is
            <a rel="mw:WikiLink" href="Missing_page">missing</a> and <a rel="mw:ExtLink" class="external" href="https://x.org">out</a>.<sup class="mw-ref reference"><a href='#cite_note-1'>[1]</a></sup> </p>
            <p> </p><p class="mw-empty-elt"></p></section>"##,
        );
        assert_eq!(
            x.article.body,
            vec![Block::Para(vec![
                text("In "),
                Inline::Link {
                    article: 3,
                    place: Place::TOP,
                    content: vec![text("mathematics")]
                },
                text(", the "),
                Inline::Styled(Style::Bold, vec![text("theorem")]),
                text(" of "),
                // A place in another article goes by its anchor.
                Inline::Link {
                    article: 4,
                    place: Place::Anchor(anchor_hash("Book_I")),
                    content: vec![Inline::Styled(Style::Italic, vec![text("Euclid")])]
                },
                text(" is missing and out."),
            ])]
        );
        assert_eq!(
            (
                x.stats.links,
                x.stats.unresolved_links,
                x.stats.citations_dropped
            ),
            (3, 1, 1)
        );
    }

    #[test]
    fn headings_sections_and_self_links() {
        let x = run(
            r##"<section data-mw-section-id="0"><p>See <a rel="mw:WikiLink" href="#Proofs">below</a> and <a rel="mw:WikiLink" href="Self#History">history</a>.</p></section>
            <section data-mw-section-id="1"><div class="mw-heading mw-heading2"><h2 id="History">History</h2></div><p>Old.</p>
              <section data-mw-section-id="2"><div class="mw-heading mw-heading3"><h3 id="Empty">Empty</h3></div></section></section>
            <section data-mw-section-id="3"><div class="mw-heading mw-heading2"><h2 id="Proofs">Proofs</h2></div><p>Many.</p></section>
            <section data-mw-section-id="4"><div class="mw-heading mw-heading2"><h2 id="References">References</h2></div>
              <div class="mw-references-wrap"><ol class="mw-references references"><li>A source</li></ol></div></section>
            <section data-mw-section-id="5"><div class="mw-heading mw-heading2"><h2 id="External_links">External links</h2></div>
              <ul><li><a rel="mw:ExtLink" class="external" href="https://a.org">A site</a></li><li><a class="external" href="https://b.org">B</a> at B</li></ul></section>"##,
        );
        let headings: Vec<String> = x
            .article
            .body
            .iter()
            .filter_map(|b| match b {
                Block::Heading { content, .. } => Some(xwa_format::content::plain_text(content)),
                _ => None,
            })
            .collect();
        assert_eq!(headings, ["History", "Proofs"]);
        let Block::Para(first) = &x.article.body[0] else {
            panic!()
        };
        assert_eq!(
            first[1],
            Inline::Link {
                article: 0,
                place: Place::Section(2),
                content: vec![text("below")]
            }
        );
        assert_eq!(
            first[3],
            Inline::Link {
                article: 0,
                place: Place::Section(1),
                content: vec![text("history")]
            }
        );
    }

    #[test]
    fn named_places_and_links_to_them() {
        let x = run(
            r##"<section data-mw-section-id="0"><p><a rel="mw:WikiLink" href="Frog_call">call</a>,
            <a rel="mw:WikiLink" href="Here">here</a>, <a rel="mw:WikiLink" href="#Euclid.27s_proof">old</a>,
            <a rel="mw:WikiLink" href="#Decomposition">later</a>, <a rel="mw:WikiLink" href="#Childhood">early</a>.<span id="Lead_place"></span></p></section>
            <section data-mw-section-id="1"><div class="mw-heading mw-heading2"><h2 id="Childhood">Early years</h2></div><p>Text.</p></section>
            <section data-mw-section-id="2"><div class="mw-heading mw-heading2"><h2 id="Empty">Empty</h2></div></section>
            <section data-mw-section-id="3"><div class="mw-heading mw-heading2"><h2 id="Euclid's_proof"><span id="Euclid.27s_proof" typeof="mw:FallbackId"></span>Euclid's proof</h2></div>
              <p id="mwAB"><span class="anchor" id="Decomposition"></span>More <sup class="mw-ref reference" id="cite_ref-1"><a href='#cite_note-1'>[1]</a></sup>text.</p></section>
            <section data-mw-section-id="4"><div class="mw-heading mw-heading2"><h2 id="Proofs">Proofs</h2></div><p>Many.</p></section>"##,
        );
        let toc: Vec<String> = x
            .article
            .body
            .iter()
            .filter_map(|b| match b {
                Block::Heading { content, .. } => Some(plain_text(content)),
                _ => None,
            })
            .collect();
        assert_eq!(toc, ["Early years", "Euclid's proof", "Proofs"]);
        // Listed: the heading whose anchor is not its text, and the named
        // places that are not headings. "Euclid's_proof", "Proofs" and the
        // place in the lead need nothing.
        assert_eq!(
            x.article.anchors,
            vec![
                Anchor {
                    hash: anchor_hash("Childhood"),
                    section: 1
                },
                Anchor {
                    hash: anchor_hash("Euclid.27s_proof"),
                    section: 2
                },
                Anchor {
                    hash: anchor_hash("Decomposition"),
                    section: 2
                },
            ]
        );
        let Block::Para(lead) = &x.article.body[0] else {
            panic!()
        };
        let places: Vec<(u32, Place)> = lead
            .iter()
            .filter_map(|i| match i {
                Inline::Link { article, place, .. } => Some((*article, *place)),
                _ => None,
            })
            .collect();
        assert_eq!(
            places,
            [
                // Through a redirect to a section of another article.
                (5, Place::Anchor(anchor_hash("Call"))),
                // Through a redirect to a section of this one.
                (0, Place::Section(3)),
                (0, Place::Section(2)),
                (0, Place::Section(2)),
                (0, Place::Section(1)),
            ]
        );
    }

    #[test]
    fn display_math_splits_its_paragraph() {
        let x = run(r#"<p>The equation:
            <span class="mwe-math-element mwe-math-element-block"><span class="mwe-math-mathml-display mwe-math-mathml-a11y" style="display: none;"><math display="block" alttext="x^2"><semantics><msup><mi>x</mi><mn>2</mn></msup></semantics></math></span><img class="mwe-math-fallback-image-display" alt="x^2" src="./_assets_/a/b.svg"></span>
            holds. Also <span class="mwe-math-element mwe-math-element-inline"><span class="mwe-math-mathml-inline mwe-math-mathml-a11y" style="display: none;"><math alttext="y"><mi>y</mi></math></span><img class="mwe-math-fallback-image-inline" alt="y"></span>.</p>"#);
        assert_eq!(
            x.article.body,
            vec![
                Block::Para(vec![text("The equation:")]),
                Block::Para(vec![
                    Inline::Styled(Style::Italic, vec![text("x")]),
                    Inline::Styled(Style::Superscript, vec![text("2")])
                ]),
                Block::Para(vec![
                    text("holds. Also "),
                    Inline::Styled(Style::Italic, vec![text("y")]),
                    text(".")
                ]),
            ]
        );
        assert_eq!((x.stats.formulas, x.stats.images_skipped), (2, 0));
    }

    #[test]
    fn lists_and_definition_lists() {
        let x = run(
            r#"<ul><li>One<ul><li>One a</li></ul></li><li></li><li>Two</li></ul><dl><dt>Term</dt><dd>Meaning</dd></dl>"#,
        );
        assert_eq!(
            x.article.body,
            vec![
                Block::List {
                    kind: ListKind::Bullet,
                    items: vec![
                        vec![
                            Block::Para(vec![text("One")]),
                            Block::List {
                                kind: ListKind::Bullet,
                                items: vec![vec![Block::Para(vec![text("One a")])]]
                            }
                        ],
                        vec![Block::Para(vec![text("Two")])],
                    ]
                },
                Block::List {
                    kind: ListKind::Definition,
                    items: vec![
                        vec![Block::Para(vec![Inline::Styled(
                            Style::Bold,
                            vec![text("Term")]
                        )])],
                        vec![Block::Para(vec![text("Meaning")])]
                    ]
                },
            ]
        );
    }

    #[test]
    fn tables_with_spans_and_captions() {
        let x = run(r#"<table class="wikitable"><caption>Sides</caption><tbody>
            <tr><th rowspan="2">Name</th><th colspan="2">Lengths</th></tr>
            <tr><th>a</th><th>b</th></tr>
            <tr><td>Small</td><td>3</td><td><ul><li>4</li><li>four</li></ul></td></tr></tbody></table>"#);
        // The caption goes with the table, for the table viewer.
        assert_eq!(x.article.body, vec![Block::TableRef(0)]);
        let t = &x.article.tables[0];
        assert_eq!(t.caption, vec![text("Sides")]);
        assert_eq!((t.rows, t.cols, t.cells.len()), (3, 3, 7));
        assert_eq!((t.cells[0].rowspan, t.cells[1].colspan), (2, 2));
        assert_eq!(
            t.cells[6].content,
            vec![text("• 4"), Inline::Break, text("• four")]
        );
    }

    #[test]
    fn infobox_rows() {
        let x = run(r#"<table class="infobox vcard"><tbody>
            <tr><th colspan="2" class="infobox-above">Pythagoras</th></tr>
            <tr><td colspan="2" class="infobox-image"><span typeof="mw:File"><img src="./_assets_/x/bust.jpg"></span><div class="infobox-caption">A bust</div></td></tr>
            <tr><th class="infobox-label">Born</th><td class="infobox-data">c. 570 BC<br>Samos</td></tr>
            <tr><th class="infobox-header">Philosophy</th></tr>
            <tr><td colspan="2" class="infobox-full-data">Ancient philosophy</td></tr>
            <tr><th class="infobox-label">Students</th><td class="infobox-data"></td></tr>
            </tbody></table><p>Text.</p>"#);
        assert_eq!(x.article.body[0], Block::InfoboxRef);
        assert_eq!(
            x.article.infobox.unwrap().rows,
            vec![
                InfoboxRow::Header(vec![text("Pythagoras")]),
                InfoboxRow::Field {
                    label: vec![text("Born")],
                    value: vec![text("c. 570 BC"), Inline::Break, text("Samos")]
                },
                InfoboxRow::Header(vec![text("Philosophy")]),
                InfoboxRow::Full(vec![text("Ancient philosophy")]),
            ]
        );
        assert_eq!(x.stats.images_skipped, 1);
    }

    #[test]
    fn a_label_ends_with_its_text_once_its_colon_goes() {
        // Swedish Wikipedia's bandy infoboxes write "År<br>:".
        let x = run(r#"<table class="infobox"><tbody>
            <tr><th class="infobox-label"><b>År</b><br>:</th><td class="infobox-data"><b>Klubb</b></td></tr>
            <tr><th class="infobox-label">:</th><td class="infobox-data">Västerås SK</td></tr>
            </tbody></table><p>Text.</p>"#);
        assert!(xwa_format::content::text_problems(&x.article).is_empty());
        assert_eq!(
            x.article.infobox.unwrap().rows,
            vec![
                InfoboxRow::Field {
                    label: vec![Inline::Styled(Style::Bold, vec![text("År")])],
                    value: vec![Inline::Styled(Style::Bold, vec![text("Klubb")])]
                },
                InfoboxRow::Full(vec![text("Västerås SK")]),
            ]
        );
    }

    #[test]
    fn chrome_is_dropped_and_hatnotes_kept() {
        let x = run(
            r#"<div class="hatnote navigation-not-searchable">For the album, see <a rel="mw:WikiLink" href="Geometry">Geometry</a>.</div>
            <table class="sidebar nomobile" role="navigation"><tr><td>Series</td></tr></table>
            <style>.x{}</style><div class="navbox" role="navigation">Nav</div>
            <figure typeof="mw:File/Thumb"><a><img src="./_assets_/x/y.jpg"></a><figcaption>Caption</figcaption></figure>
            <p>Body<span style="display:none">hidden</span>.</p>
            <meta property="mw:PageProp/disambiguation">"#,
        );
        assert_eq!(
            x.article.body,
            vec![
                Block::Para(vec![Inline::Styled(
                    Style::Italic,
                    vec![
                        text("For the album, see "),
                        Inline::Link {
                            article: 5,
                            place: Place::TOP,
                            content: vec![text("Geometry")]
                        },
                        text(".")
                    ]
                )]),
                Block::Para(vec![text("Body.")]),
            ]
        );
        assert_eq!(x.flags, article_flags::DISAMBIGUATION);
        assert_eq!(x.stats.images_skipped, 1);
    }

    #[test]
    fn same_style_runs_merge_and_whitespace_collapses() {
        let x = run("<p><i>d</i><i>s</i>  <b> a </b> b<br> <br>c </p>");
        assert_eq!(
            x.article.body,
            vec![Block::Para(vec![
                Inline::Styled(Style::Italic, vec![text("ds")]),
                text(" "),
                Inline::Styled(Style::Bold, vec![text("a ")]),
                text("b"),
                Inline::Break,
                text("c"),
            ])]
        );
    }
}

#[cfg(test)]
mod more_tests {
    use super::*;

    struct Nothing;

    impl Resolver for Nothing {
        fn article(&self, _: &str) -> Option<u32> {
            None
        }
    }

    fn run(body: &str) -> Extracted {
        let html =
            format!("<html><body><div class=\"mw-parser-output\">{body}</div></body></html>");
        extract(&html, "T", "T", 0, &Nothing)
    }

    fn text(s: &str) -> Inline {
        Inline::Text(s.to_string())
    }

    #[test]
    fn chemical_formulas_keep_stacked_scripts_inline() {
        let x = run(
            r#"<p>C<span class="nowrap"><span style="display:inline-block"><sup style="x"></sup><br><sub style="x">2</sub></span></span>H<sub>5</sub></p>"#,
        );
        assert_eq!(
            x.article.body,
            vec![Block::Para(vec![
                text("C"),
                Inline::Styled(Style::Subscript, vec![text("2")]),
                text("H"),
                Inline::Styled(Style::Subscript, vec![text("5")]),
            ])]
        );
    }

    #[test]
    fn a_list_of_links_before_the_references_goes_only_from_a_section_of_them() {
        let ext = |t: &str| {
            format!(r#"<a rel="mw:ExtLink" class="external text" href="https://x.org/">{t}</a>"#)
        };
        let body = format!(
            r#"<section data-mw-section-id="0"><p>Marananga is a locality in the Barossa Valley, known for its wineries and the old road that runs through it.<sup class="mw-ref reference"><a href='./T#cite_note-1'>[1]</a></sup></p></section>
            <section data-mw-section-id="1"><div class="mw-heading mw-heading2"><h2 id="Tourism">Tourism</h2></div>
            <p><b>Wineries</b></p><ul><li>Greenock Creek Wines</li><li>Two Hands Wines</li></ul>
            <p><b>Distilleries</b></p><ul><li>{distillers}</li></ul></section>
            <section data-mw-section-id="2"><div class="mw-heading mw-heading2"><h2 id="Weblinks">Weblinks</h2></div>
            <span>
            </span><div class="sisterproject"><b><a rel="mw:ExtLink" class="external text" href="https://commons.wikimedia.org/wiki/Marananga">Commons: Marananga</a></b> – Album mit Bildern</div>
            <div class="sisterproject"><b><a rel="mw:WikiLink/Interwiki" class="extiw external" href="https://de.wiktionary.org/wiki/Marananga">Wiktionary: Marananga</a></b> – Bedeutungserklärungen</div>
            <ul><li>{site}</li><li>{council}</li></ul></section>
            <section data-mw-section-id="3"><div class="mw-heading mw-heading2"><h2 id="References">References</h2></div>
            <div class="mw-references-wrap"><ol class="mw-references references"><li>A source</li></ol></div></section>"#,
            distillers = ext("Seppeltsfield Road Distillers"),
            site = ext("Marananga"),
            council = ext("Barossa Council"),
        );
        let headings: Vec<String> = run(&body)
            .article
            .body
            .iter()
            .filter_map(|b| match b {
                Block::Heading { content, .. } => Some(plain_text(content)),
                Block::List { items, .. } => Some(format!("{} items", items.len())),
                _ => None,
            })
            .collect();
        // The distilleries stay with the wineries; "Weblinks" goes, and
        // "References" with nothing left under it.
        assert_eq!(headings, ["Tourism", "2 items", "1 items"], "{headings:?}");
    }

    #[test]
    fn a_list_of_books_keeps_the_one_that_links_to_its_copy_online() {
        let body = r#"<p>The Watch Tower Society has published four official histories of Jehovah's Witnesses; the most recent one is online.<sup class="mw-ref reference"><a href='./T#cite_note-1'>[1]</a></sup></p>
            <div class="mw-heading mw-heading2"><h2 id="References">References</h2></div>
            <div class="mw-references-wrap"><ol class="mw-references references"><li>A source</li></ol></div>
            <div class="mw-heading mw-heading2"><h2 id="Further_reading">Further reading</h2></div>
            <ul><li><i>Qualified To Be Ministers</i> (1955)</li><li><i>Jehovah's Witnesses in the Divine Purpose</i> (1959)</li><li><i>Proclaimers of God's Kingdom</i> (1993)</li><li><i><a rel="mw:ExtLink" class="external text" href="https://x.org/">God's Kingdom Rules!</a></i> (2014)</li></ul>"#;
        let x = run(body);
        let items = x.article.body.iter().find_map(|b| match b {
            Block::List { items, .. } => Some(items.len()),
            _ => None,
        });
        assert_eq!(items, Some(4), "{:?}", x.article.body);
    }

    #[test]
    fn a_quotes_source_stays_in_a_page_without_references() {
        // Wikiquote: no references, no prose, and its last section quotes,
        // each with its source under it. The second's words link to
        // articles of Wikipedia (Wikiquote's "Labyrinth").
        let body = r#"<div class="mw-heading mw-heading2"><h2 id="Quotes">Quotes</h2></div>
            <ul><li>All the world's a stage.<ul><li><a rel="mw:ExtLink" class="external text" href="https://x.org/">As You Like It</a> (1623)</li></ul></li></ul>
            <ul><li>I remember the whirr and whine of her black <a rel="mw:WikiLink/Interwiki" href="https://en.wikipedia.org/wiki/Sewing%20machine#Industrial_competition" title="w:Sewing machine" class="extiw external">Singer</a>,<br>the gold traceries on the cast iron rod<br>by the wheel that lifted and lowered the needle.<br>Threading, eyepieces, winding the turquoise string<br>through hooks, around miniscule wheels, up and down,<br>her <a rel="mw:WikiLink/Interwiki" href="https://en.wikipedia.org/wiki/Ariadne" title="wikipedia:Ariadne" typeof="mw:Transclusion" class="extiw external">Ariadne</a> hands clever in labyrinths,..
            <ul><li><a rel="mw:WikiLink" href="Julia_Alvarez" title="Julia Alvarez">Julia Alvarez</a>, "New Clothes" <i>Homecoming</i> (1984) p. 39.</li></ul></li></ul>"#;
        let x = run(body);
        // Both quotes, each with its source: the second's words link to an
        // article of Wikipedia.
        let quotes: Vec<_> = x
            .article
            .body
            .iter()
            .filter_map(|b| match b {
                Block::List { items, .. } => Some(items),
                _ => None,
            })
            .collect();
        assert_eq!(quotes.len(), 2, "{:?}", x.article.body);
        for items in quotes {
            assert!(
                matches!(&items[0][..], [Block::Para(_), Block::List { .. }]),
                "{:?}",
                items
            );
        }
    }

    #[test]
    fn a_collapsible_box_titled_with_a_list_keeps_the_list() {
        // Beryl May Dent's list of her program's features: each a box whose
        // title is a list entry, its details inside.
        let x = run(
            r#"<div class="hidden-begin mw-collapsible"><div class="hidden-title"><div><ul><li><span class="nobold"><i>Mathematical functions</i>.</span></li></ul></div></div><div class="hidden-content mw-collapsible-content"><ul><li>Exponential.</li></ul></div></div>"#,
        );
        assert!(
            matches!(
                &x.article.body[..],
                [Block::List { .. }, Block::List { .. }]
            ),
            "{:?}",
            x.article.body
        );
    }

    #[test]
    fn explanatory_notes_stay_with_their_marks() {
        // Parsoid's marks: an explanatory note in a group of its own
        // ("lower-alpha"), and a citation.
        let mark = |id: &str, group: &str, text: &str| {
            format!(
                r#"<sup class="mw-ref reference" typeof="mw:Extension/ref"><a href="./T#cite_note-{id}" data-mw-group="{group}"><span class="mw-reflink-text"><span class="cite-bracket">[</span>{text}<span class="cite-bracket">]</span></span></a></sup>"#
            )
        };
        let entry = |id: &str, number: &str, body: &str| {
            format!(
                r##"<li id="cite_note-{id}" data-mw-footnote-number="{number}"><span class="mw-cite-backlink"><a href="#cite_ref-{id}"><span class="mw-linkback-text">↑</span></a></span> <span class="mw-reference-text reference-text">{body}</span></li>"##
            )
        };
        let cite = r#"<cite class="citation web cs1">Smith, J. (2001). <a rel="mw:ExtLink" class="external text" href="https://x.org/">"Doak Walker Award winners"</a>. <i>NFL.com</i>.</cite>"#;
        let body = format!(
            r#"<p>Gordon went 15th{a}{one}, from San Francisco{trade}.</p>
            <div class="mw-heading mw-heading2"><h2 id="Notes">Notes</h2></div>
            <div class="reflist"><div class="mw-references-wrap"><ol class="mw-references references" data-mw-group="lower-alpha">{note}</ol></div></div>
            <div class="mw-heading mw-heading2"><h2 id="Trades">Trades</h2></div>
            <p><b>Round 1</b></p>
            <div class="mw-references-wrap"><ol class="mw-references references" data-mw-group="R1 –">{trade_entry}</ol></div>
            <div class="mw-heading mw-heading2"><h2 id="References">References</h2></div>
            <div class="mw-references-wrap"><ol class="mw-references references">{citation}</ol></div>
            <div class="mw-references-wrap"><ol class="mw-references references" data-mw-group="source">{source}</ol></div>"#,
            a = mark("a-1", "lower-alpha", "a"),
            one = mark("1", "", "1"),
            trade = mark("t-1", "R1 –", "R1 – 1"),
            note = entry("a-1", "a", "Running backs went later from 2013."),
            trade_entry = entry(
                "t-1",
                "1",
                "<b>No. 15: San Francisco → San Diego.</b> For picks 17 and 117."
            ),
            citation = entry("1", "1", cite),
            source = entry("s-1", "1", cite),
        );
        let x = run(&body);
        let lines: Vec<String> = x
            .article
            .body
            .iter()
            .map(|b| match b {
                Block::Heading { content, .. } => format!("# {}", plain_text(content)),
                Block::Para(run) => plain_text(run),
                Block::List { items, .. } => items
                    .iter()
                    .map(|i| match &i[0] {
                        Block::Para(run) => format!("- {}", plain_text(run)),
                        b => format!("{b:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                b => format!("{b:?}"),
            })
            .collect();
        assert_eq!(
            lines,
            [
                "Gordon went 15th[a], from San Francisco[R1 – 1].",
                "# Notes",
                "- [a] Running backs went later from 2013.",
                "# Trades",
                "Round 1",
                "- [R1 – 1] No. 15: San Francisco → San Diego. For picks 17 and 117.",
            ],
            "{lines:?}"
        );
        // Each mark leads to its note's section, in superscript.
        let Block::Para(run) = &x.article.body[0] else {
            panic!()
        };
        let places: Vec<_> = run
            .iter()
            .filter_map(|i| match i {
                Inline::Link { place, content, .. } => {
                    assert!(matches!(
                        &content[..],
                        [Inline::Styled(Style::Superscript, _)]
                    ));
                    Some(*place)
                }
                _ => None,
            })
            .collect();
        assert_eq!(places, [Place::Section(1), Place::Section(2)]);
    }

    #[test]
    fn what_points_elsewhere_or_says_nothing_is_left_out() {
        let ext = |t: &str| {
            format!(r#"<a rel="mw:ExtLink" class="external text" href="https://x.org/">{t}</a>"#)
        };
        let wayback = r#" Archived 2012 at the <a rel="mw:WikiLink" href="Wayback_Machine">Wayback Machine</a>"#;
        let body = format!(
            r#"<div class="excerpt-block"><div role="note" class="hatnote">This section is an excerpt from Goodreads.<span class="mw-editsection-like "><span class="mw-editsection-bracket">[</span>{edit}<span class="mw-editsection-bracket">]</span></span></div></div>
            <p>Seen at <span class="geo-default">69°S 2°W</span><span class="geo-multi-punct"> / </span><span class="geo-nondefault">-69, -2</span>, in 1820.</p>
            <div class="mw-heading mw-heading2"><h2 id="References">References</h2></div>
            <div class="mw-heading mw-heading3"><h3 id="Citations">Citations</h3></div>
            <div class="mw-references-wrap"><ol class="mw-references references"><li>A source</li></ol></div>
            <p><b>Attribution</b></p>
            <dl><dt>Books</dt></dl>
            <div class="mw-heading mw-heading2"><h2 id="External_links">External links</h2></div>
            <table class="infobox"><tr><th>External videos</th></tr><tr><td><span typeof="mw:File"><img src="./_assets_/v.png" width="16" height="16"></span> {video}</td></tr></table>
            <ul><li>{a}{wayback}</li><li>{b}</li><li>Plain text</li><li>Agency for Toxic Substances: {atsdr}</li><li>"{dealer}"; website of a dealer who has sold six signed copies of the amendment.</li></ul>
            <p><b>Digital editions</b></p>
            <ul><li>{folger}</li></ul>
            <p><span class="noviewer sister-inline-image"><img src="./_assets_/c.png" width="12" height="16"></span><span> Media related to </span><a class="extiw external" href="https://commons.wikimedia.org/">X</a><span> at Wikimedia Commons</span></p>
            <p><span class="geo-inline-hidden"><style>.mw-parser-output .geo-default,.mw-parser-output .geo-dms,.mw-parser-output .geo-dec{{display:inline}}.mw-parser-output .geo-nondefault{{display:none}}</style><span class="geo-default">90°S 0°E</span></span></p>
            <div class="hidden-begin"><div class="hidden-title">Titles and succession</div><div class="hidden-content"><div class="navbox">Kings</div></div></div>"#,
            edit = ext("edit"),
            video = ext("Old film"),
            a = ext("Protein database"),
            b = ext("Proteopedia"),
            dealer = ext("Abolishing Slavery"),
            atsdr = ext("Chlorine"),
            folger = ext("Folger Digital Texts"),
        );
        let x = run(&body);
        assert_eq!(
            x.article.body,
            vec![
                // Coordinates shown beside the title come first, on their
                // own.
                Block::Para(vec![text("90°S 0°E")]),
                Block::Para(vec![styled(
                    Style::Italic,
                    vec![text("This section is an excerpt from Goodreads.")]
                )]),
                Block::Para(vec![text("Seen at 69°S 2°W, in 1820.")]),
                // The list loses its links to other websites, with what
                // they say about them, but not the entry that is not one,
                // so its heading stays. The label of a list that went goes.
                Block::Heading {
                    level: 2,
                    content: vec![text("External links")]
                },
                Block::List {
                    kind: ListKind::Bullet,
                    items: vec![vec![Block::Para(vec![text("Plain text")])]]
                },
            ]
        );

        // A "See also" of articles in other languages' Wikipedias, or one
        // with a link to another website among its articles, keeps them;
        // so does, in a page without references, an entry describing what
        // it links to.
        let body = format!(
            r#"<div class="mw-heading mw-heading2"><h2 id="See_also">See also</h2></div><ul><li><a rel="mw:WikiLink/Interwiki" class="extiw external" href="https://uk.wikipedia.org/wiki/X">Sumykhimprom</a></li><li>Azot (Cherkasy)</li></ul>
            <ul><li><a rel="mw:WikiLink" href="Geometry">Geometry</a></li><li>{factsheet}</li></ul>
            <ul><li>{brianqc} – has an open C level API for quantum chemistry simulations on GPUs, of <a rel="mw:WikiLink" href="Geometry">Q-Chem</a></li></ul>"#,
            factsheet = ext("ANL factsheet"),
            brianqc = ext("BrianQC"),
        );
        let x = run(&body);
        let names: Vec<String> = x
            .article
            .body
            .iter()
            .flat_map(|b| match b {
                Block::List { items, .. } => items.clone(),
                _ => Vec::new(),
            })
            .map(|i| match &i[0] {
                Block::Para(run) => plain_text(run),
                b => format!("{b:?}"),
            })
            .collect();
        assert_eq!(
            names,
            [
                "Sumykhimprom",
                "Azot (Cherkasy)",
                "Geometry",
                "BrianQC – has an open C level API for quantum chemistry simulations on GPUs, of Q-Chem"
            ],
            "{names:?}"
        );

        // In the text, before its last paragraph of prose or footnote mark,
        // such an entry is a place to go or a point made, and stays. Before
        // the list of references, so is a work: only a list of nothing but
        // links to other websites goes there. After it, a bold sentence is content,
        // not a label, and keeps its heading.
        let body = format!(
            r#"<div class="mw-heading mw-heading2"><h2 id="By_plane">By plane</h2></div>
            <ul><li>{tui} flies from Amsterdam (AMS);</li></ul>
            <div class="mw-heading mw-heading2"><h2 id="Go_next">Go next</h2></div>
            <p>Ferries leave the harbour every hour in summer and twice a day in winter, weather permitting, from the quay.</p>
            <ul><li>{tmf}: tests cycle temperature and strain in two limiting modes.<sup class="mw-ref reference"><a href='#cite_note-1'>[1]</a></sup></li></ul>
            <div class="mw-heading mw-heading2"><h2 id="Works">Works</h2></div>
            <ul><li><i>{medals}</i>. 2 vols, 1844.</li><li><i>{wonders}</i>. <a rel="mw:WikiLink" href="./Relfe">Relfe</a>, 1838.</li></ul>
            <div class="mw-heading mw-heading2"><h2 id="References">References</h2></div>
            <div class="mw-references-wrap"><ol class="mw-references references"><li>A source</li></ol></div>
            <div class="mw-heading mw-heading2"><h2 id="Contact">Contact</h2></div>
            <p><b>Call 112 in an emergency.</b></p>
            <ul><li>{office}</li></ul>"#,
            tui = ext("TUIfly"),
            tmf = ext("TMF loading"),
            medals = ext("The Medals of Creation"),
            wonders = ext("The Wonders of Geology"),
            office = ext("Tourist office"),
        );
        let lines: Vec<String> = run(&body)
            .article
            .body
            .iter()
            .map(|b| match b {
                Block::Heading { content, .. } => format!("# {}", plain_text(content)),
                Block::Para(run) => plain_text(run),
                Block::List { items, .. } => match &items[0][0] {
                    Block::Para(run) => format!("- {}", plain_text(run)),
                    b => format!("{b:?}"),
                },
                b => format!("{b:?}"),
            })
            .collect();
        assert_eq!(
            lines,
            [
                "# By plane",
                "- TUIfly flies from Amsterdam (AMS);",
                "# Go next",
                "Ferries leave the harbour every hour in summer and twice a day in winter, weather permitting, from the quay.",
                "- TMF loading: tests cycle temperature and strain in two limiting modes.",
                "# Works",
                "- The Medals of Creation. 2 vols, 1844.",
                "# Contact",
                "Call 112 in an emergency.",
            ],
            "{lines:?}"
        );

        // In a page without references, as in the OpenStreetMap wiki or
        // Wikivoyage, links to other websites are what it lists and stay,
        // but in its last section. A section of only a bold line keeps its
        // heading when nothing was left out of it.
        let body = format!(
            r#"<div class="mw-heading mw-heading2"><h2 id="Title">Title</h2></div>
            <p><b>Mapping hospitals (online)</b></p>
            <div class="mw-heading mw-heading2"><h2 id="Libraries">Libraries</h2></div>
            <ul><li>{gdal} – reads and writes vector data</li><li>{proj}</li></ul>
            <table><tr><td>{forum}</td></tr></table>
            <div class="mw-heading mw-heading2"><h2 id="External_links">External links</h2></div>
            <p><b>Sites</b></p>
            <ul><li>{site}</li></ul>"#,
            gdal = ext("GDAL"),
            proj = ext("PROJ"),
            forum = ext("OSM Forum"),
            site = ext("Official website"),
        );
        let body = run(&body).article.body;
        assert!(
            matches!(
                &body[..],
                [
                    Block::Heading { .. },
                    Block::Para(_),
                    Block::Heading { .. },
                    Block::List { items, .. },
                    Block::TableRef(_)
                ] if items.len() == 2
            ),
            "{body:?}"
        );

        // A last section with prose of its own is text, and keeps its
        // links.
        let body = format!(
            r#"<div class="mw-heading mw-heading2"><h2 id="Relations">Relations</h2></div>
            <p>The harbour's routes are mapped as relations, one for the town and the pier and one for the river walk along the docks.</p>
            <ul><li>Town &amp; Pier {town}</li><li>River {river}</li></ul>"#,
            town = ext("1598873"),
            river = ext("1598874"),
        );
        let body = run(&body).article.body;
        assert!(
            matches!(&body[..], [Block::Heading { .. }, Block::Para(_), Block::List { items, .. }] if items.len() == 2),
            "{body:?}"
        );

        // Coordinates shown beside the title stay in an infobox's row, and
        // are not repeated at the top.
        let x = run(
            r#"<table class="infobox"><tr><th>Coordinates</th><td><span class="geo-inline-hidden"><span class="geo-default">34.056°N 118.243°W</span></span></td></tr></table>"#,
        );
        let shown = xwa_format::text::article_text(&x.article, &|_| None);
        assert!(shown.contains("Coordinates: 34.056°N 118.243°W"), "{shown}");
        assert!(
            !matches!(x.article.body.first(), Some(Block::Para(_))),
            "{shown}"
        );

        // In an article, a box of identifiers is data: its rows say what
        // each link is.
        let body = format!(
            r#"<table><tr><th>MeSH</th><td>{mesh}</td></tr><tr><th>ICD-10</th><td>{icd}</td></tr></table>
            <div class="mw-references-wrap"><ol class="mw-references references"><li>A source</li></ol></div>"#,
            mesh = ext("D018496"),
            icd = ext("T59.8"),
        );
        let body = run(&body).article.body;
        assert!(matches!(&body[..], [Block::TableRef(_)]), "{body:?}");
    }

    #[test]
    fn infobox_labels_lists_and_empty_headers() {
        let x = run(r#"<table class="infobox biota"><tbody>
            <tr><th colspan="2">Red fox</th></tr>
            <tr><th colspan="2">Conservation status</th></tr>
            <tr><td colspan="2"><span typeof="mw:File"><img src="./_assets_/x/status.png"></span></td></tr>
            <tr><th colspan="2">Scientific classification</th></tr>
            <tr><td>Kingdom:</td><td>Animalia</td></tr>
            <tr><td>CAS Number</td><td><ul><li><a rel="mw:ExtLink" class="external text" href="https://x.org/64-17-5">64-17-5</a></li></ul></td></tr>
            <tr><th colspan="2">Synonyms</th></tr>
            </tbody></table>
            <table class="clade"><tr><td>tree</td></tr></table>
            <table class="wikitable"><caption><b>Bold</b> caption</caption><tr><td>a</td></tr></table>"#);
        assert_eq!(
            x.article.infobox.unwrap().rows,
            vec![
                InfoboxRow::Header(vec![text("Red fox")]),
                InfoboxRow::Header(vec![text("Scientific classification")]),
                InfoboxRow::Field {
                    label: vec![text("Kingdom")],
                    value: vec![text("Animalia")]
                },
                InfoboxRow::Field {
                    label: vec![text("CAS Number")],
                    value: vec![text("64-17-5")]
                },
            ]
        );
        assert_eq!(
            x.stats.trees, 0,
            "a clade table without branches is no tree"
        );
        assert_eq!(x.article.body[1], Block::TableRef(0));
        assert_eq!(
            x.article.tables[0].caption,
            vec![
                Inline::Styled(Style::Bold, vec![text("Bold")]),
                text(" caption")
            ]
        );
    }
}

#[cfg(test)]
mod image_tests {
    use super::*;

    /// Resolves articles "A" (1) and images under `_assets_/` by name.
    struct WithImages;

    impl Resolver for WithImages {
        fn article(&self, path: &str) -> Option<u32> {
            (path == "A").then_some(1)
        }

        fn image(&self, path: &str) -> Option<u32> {
            match path {
                "_assets_/h/Photo.jpg" => Some(10),
                "_assets_/h/Diagram.svg.png" => Some(11),
                "_assets_/h/Flag.png" => Some(12),
                _ => None,
            }
        }
    }

    fn run(body: &str) -> Extracted {
        let html =
            format!("<html><body><div class=\"mw-parser-output\">{body}</div></body></html>");
        extract(&html, "T", "T", 0, &WithImages)
    }

    fn text(s: &str) -> Inline {
        Inline::Text(s.to_string())
    }

    #[test]
    fn a_collapsible_box_of_a_picture_keeps_its_title() {
        // A German town's locator map: a box in the infobox whose title is
        // the map's caption, kept with the map.
        let x = run(
            r#"<table class="infobox"><tr><td colspan="2"><span class="mw-empty-elt"><style>.mw-parser-output .hidden-begin{box-sizing:border-box;width:100%;padding:5px;border:none;font-size:95%}.mw-parser-output .hidden-title{font-weight:bold;line-height:1.6;text-align:left}.mw-parser-output .hidden-content{text-align:left}</style></span><div class="hidden-begin mw-collapsible mw-collapsed"><div class="hidden-title">Location of Großeibstadt within Rhön-Grabfeld district</div><div class="hidden-content mw-collapsible-content"><figure class="noresize"><span><img src="./_assets_/h/Photo.jpg" width="220" height="150"></span><figcaption></figcaption></figure></div></div></td></tr></table>"#,
        );
        let shown = xwa_format::text::article_text(&x.article, &|_| None);
        assert!(shown.contains("Location of Großeibstadt"), "{shown}");
    }

    /// Template:Clade's markup for one clade: each branch is a label and
    /// a leaf or inner clade, then the text under the branch.
    fn clade(branches: &[(&str, &str, &str)]) -> String {
        let mut out = String::from(r#"<table class="clade"><tbody>"#);
        for (i, (label, content, sub)) in branches.iter().enumerate() {
            let first = if i == 0 { " first" } else { "" };
            out.push_str(&format!(
                r#"<tr><td class="clade-label{first}">{label}</td><td rowspan="2" class="clade-leaf"><div><span class="mw-empty-elt"><style>.x{{}}</style></span>{content}</div></td><td class="clade-bar" rowspan="2"><div style="position:absolute">Bar</div></td></tr><tr><td class="clade-slabel">{sub}</td></tr>"#
            ));
        }
        out.push_str("</tbody></table>");
        out
    }

    fn tree_text(x: &Extracted) -> String {
        xwa_format::text::article_text(&x.article, &|id| Some(format!("#{id}")))
    }

    #[test]
    fn cladograms_become_trees() {
        let pair = clade(&[
            (
                "",
                r#"<p><a rel="mw:WikiLink" href="A">Tiger</a> <span typeof="mw:File"><img src="./_assets_/h/Photo.jpg" width="70" height="32"></span></p>"#,
                "",
            ),
            ("", "<p>Snow leopard</p>", "2 Ma"),
        ]);
        // A bare stem (an unlabelled clade of one) leads to the pair.
        let stem = clade(&[("", &pair, "")]);
        let genus = clade(&[(
            "<i>Panthera</i>",
            &clade(&[("", &stem, ""), ("", "<p><b>Lion</b></p>", "")]),
            "",
        )]);
        let x = run(&format!(
            r#"<table class="infobox"><tr><th>Groups</th><td>{small}</td></tr></table>
               <table style="float:right"><tbody>
                 <tr><td style="padding:5px"><div class="clade">{genus}</div></td></tr>
                 <tr><td style="font-size:88%">Phylogeny of <i>Panthera</i><sup class="mw-ref reference"><a>[1]</a></sup></td></tr>
               </tbody></table>
               <div class="thumb tright"><div class="thumbinner"><div class="thumbimage">{small}</div><div class="thumbcaption">Framed</div></div></div>
               <table class="wikitable"><tr><th>Nuclear</th><th>Mitochondrial</th></tr>
                 <tr><td>{small}</td><td>{small}</td></tr></table>
               <table class="wikitable"><tr><td>Cell</td><td>{small}</td></tr></table>"#,
            small = clade(&[("", "<p>a</p>", ""), ("", "<p>b</p>", "")]),
        ));
        assert_eq!(
            tree_text(&x),
            "# T
[infobox]
  Groups: a · b

[tree: Phylogeny of *Panthera*]
*Panthera*
├─┬─ [Tiger](#1 #1) [icon: image 0, 32/16 em]
│ └─ Snow leopard [2 Ma]
└─ **Lion**

[tree: Framed]
┬─ a
└─ b

[tree: Nuclear]
┬─ a
└─ b

[tree: Mitochondrial]
┬─ a
└─ b

[tree: Cell]
┬─ a
└─ b

"
        );
        assert_eq!(x.stats.trees, 5);
        assert_eq!(x.stats.tables, 0);
    }

    #[test]
    fn tick_and_cross_pictures_become_marks() {
        // As a ZIM without pictures has {{Yes check}} and {{No}} (alt text
        // only), as one with pictures has them, a picture too big to be a
        // mark, an empty yes cell, and a cell with only a colour.
        let x = run(
            r#"<table class="wikitable"><tr><th>Gene</th><th>A</th><th>B</th><th>C</th><th>D</th><th>E</th></tr>
            <tr><td>ATM</td>
            <td class="table-yes2 skin-invert"><span typeof="mw:File"><span title="Yes"><img alt="Yes" src="data:image/svg+xml;charset=UTF-8,x" width="13" height="13"></span></span></td>
            <td class="table-no2"><span typeof="mw:File"><img alt="No" src="./_assets_/h/Flag.png" width="13" height="13"></span></td>
            <td><span typeof="mw:File"><img alt="Yes" src="./_assets_/h/Photo.jpg" width="120" height="90"></span></td>
            <td class="table-yes"></td>
            <td style="background:#ace1af"></td></tr></table>"#,
        );
        let cells: Vec<Vec<Inline>> = x.article.tables[0]
            .cells
            .iter()
            .skip(6)
            .map(|c| c.content.clone())
            .collect();
        assert_eq!(cells[0], vec![text("ATM")]);
        assert_eq!(cells[1], vec![text("✓")]);
        assert_eq!(cells[2], vec![text("✗")]);
        assert!(!cells[3].contains(&text("✓")), "too big to be a mark");
        assert_eq!(cells[4], vec![text("✓")]);
        assert!(cells[5].is_empty(), "a colour alone says nothing for sure");
    }

    #[test]
    fn figures_galleries_infobox_images_and_icons() {
        let x = run(r#"<table class="infobox"><tbody>
              <tr><td class="infobox-image"><span typeof="mw:File"><a><img src="./_assets_/h/Photo.jpg" width="220" height="150"></a></span><div class="infobox-caption">A bust</div></td></tr>
              <tr><th>Flag</th><td><span typeof="mw:File"><img src="./_assets_/h/Flag.png" width="23" height="15"></span> Greece</td></tr>
            </tbody></table>
            <figure typeof="mw:File/Thumb"><a><img src="./_assets_/h/Diagram.svg.png" data-file-type="drawing" data-file-width="600" data-file-height="400" width="300" height="200"></a><figcaption>The <a rel="mw:WikiLink" href="A">proof</a></figcaption></figure>
            <figure typeof="mw:File/Thumb"><a><img src="./_assets_/h/Missing.jpg"></a><figcaption>Gone</figcaption></figure>
            <ul class="gallery mw-gallery-traditional"><li class="gallerybox"><div class="thumb"><span typeof="mw:File"><img src="./_assets_/h/Photo.jpg"></span></div><div class="gallerytext">Again</div></li></ul>
            <p>See <span typeof="mw:File"><img src="./_assets_/h/Flag.png" width="20" height="14"></span> here.</p>"#);
        // The photo is used twice but listed once.
        assert_eq!(
            x.images,
            vec![
                ImageUse {
                    key: 10,
                    kind: Kind::Photo,
                    source_size: (0, 0)
                },
                ImageUse {
                    key: 12,
                    kind: Kind::Icon,
                    source_size: (0, 0)
                },
                ImageUse {
                    key: 11,
                    kind: Kind::Drawing,
                    source_size: (600, 400)
                },
            ]
        );
        assert_eq!(
            x.article.infobox.unwrap().rows,
            vec![
                InfoboxRow::Image {
                    image: 0,
                    caption: vec![text("A bust")]
                },
                InfoboxRow::Field {
                    label: vec![text("Flag")],
                    // 15 px high on a page of 16 px text.
                    value: vec![
                        Inline::Icon {
                            image: 1,
                            height: 15
                        },
                        text(" Greece")
                    ]
                },
            ]
        );
        assert_eq!(
            x.article.body,
            vec![
                Block::InfoboxRef,
                Block::Figure {
                    image: 2,
                    caption: vec![
                        text("The "),
                        Inline::Link {
                            article: 1,
                            place: Place::TOP,
                            content: vec![text("proof")]
                        }
                    ]
                },
                Block::Gallery(vec![(0, vec![text("Again")])]),
                // The same image, drawn smaller here.
                Block::Para(vec![
                    text("See "),
                    Inline::Icon {
                        image: 1,
                        height: 14
                    },
                    text(" here.")
                ]),
            ]
        );
        assert_eq!((x.stats.images, x.stats.images_skipped), (5, 1));
    }

    #[test]
    fn image_ids_can_be_remapped() {
        let mut x = run(
            r#"<figure typeof="mw:File/Thumb"><img src="./_assets_/h/Photo.jpg"></figure><p><img src="./_assets_/h/Flag.png" width="20" height="10"></p>"#,
        );
        for_each_image_mut(&mut x.article, &mut |i| *i += 100);
        assert_eq!(
            x.article.body,
            vec![
                Block::Figure {
                    image: 100,
                    caption: vec![]
                },
                Block::Para(vec![Inline::Icon {
                    image: 101,
                    height: 10
                }])
            ]
        );
    }

    #[test]
    fn icon_heights_follow_the_page_text_size() {
        let icon = |html: &str| match &run(html).article.body[..] {
            [Block::Para(run)] => run.clone(),
            other => panic!("{other:?}"),
        };
        let img = r#"<p><img src="./_assets_/h/Flag.png" width="21" height="14"></p>"#;
        // Small text (14 px): 14 px is one line.
        let small = format!(
            r#"<html class="vector-feature-custom-font-size-clientpref-0"><body>{img}</body></html>"#
        );
        assert_eq!(
            icon(&small),
            [Inline::Icon {
                image: 0,
                height: 16
            }]
        );
        // Without a height, from the width and the original's proportions.
        let wide = r#"<p><span><img src="./_assets_/h/Flag.png" width="32" data-file-width="300" data-file-height="200"></span></p>"#;
        assert_eq!(
            icon(wide),
            [Inline::Icon {
                image: 0,
                height: 21
            }]
        );
    }
}

#[cfg(test)]
mod formula_tests {
    use super::*;
    use xwa_format::content::MathItem;

    /// Draws every formula except `\ce{...}` as one glyph.
    struct Draws;

    impl Resolver for Draws {
        fn article(&self, _: &str) -> Option<u32> {
            None
        }

        fn formula(&self, tex: &str, display: bool) -> Option<Formula> {
            (!tex.contains("\\ce")).then(|| Formula {
                display,
                width: 1000,
                ascent: 700,
                descent: 200,
                items: vec![MathItem::Glyph {
                    glyph: 7,
                    scale: 0,
                    dx: 0,
                    dy: 0,
                }],
                fallback_image: None,
            })
        }
    }

    fn math(class: &str, tex: &str, mathml: &str) -> String {
        format!(
            r#"<span class="mwe-math-element {class}"><span class="mwe-math-mathml-a11y" style="display: none;"><math alttext="{tex}">{mathml}</math></span><img class="mwe-math-fallback-image-inline" alt="{tex}"></span>"#
        )
    }

    #[test]
    fn formulas_are_drawn_with_a_text_fallback() {
        let body = format!(
            "<p>Since {} and{}we get {}.</p>",
            math(
                "mwe-math-element-inline",
                r"{\displaystyle a}",
                "<mi>a</mi>"
            ),
            math("mwe-math-element-block", r"{\displaystyle b}", "<mi>b</mi>"),
            math(
                "mwe-math-element-inline",
                r"{\displaystyle {\ce {H2O}}}",
                "<msub><mi>H</mi><mn>2</mn></msub><mi>O</mi>"
            ),
        );
        let html =
            format!("<html><body><div class=\"mw-parser-output\">{body}</div></body></html>");
        let x = extract(&html, "T", "T", 0, &Draws);
        let drawn = |display| Formula {
            display,
            width: 1000,
            ascent: 700,
            descent: 200,
            items: vec![MathItem::Glyph {
                glyph: 7,
                scale: 0,
                dx: 0,
                dy: 0,
            }],
            fallback_image: None,
        };
        assert_eq!(
            x.article.body,
            vec![
                Block::Para(vec![
                    Inline::Text("Since ".into()),
                    Inline::Math(drawn(false)),
                    Inline::Text(" and".into())
                ]),
                Block::MathBlock(drawn(true)),
                Block::Para(vec![
                    Inline::Text("we get ".into()),
                    Inline::Styled(Style::Italic, vec![Inline::Text("H".into())]),
                    Inline::Styled(Style::Subscript, vec![Inline::Text("2".into())]),
                    Inline::Styled(Style::Italic, vec![Inline::Text("O".into())]),
                    Inline::Text(".".into()),
                ]),
            ]
        );
        assert_eq!((x.stats.formulas, x.stats.formulas_drawn), (3, 2));
    }
}
