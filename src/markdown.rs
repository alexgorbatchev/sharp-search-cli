use crate::sites::{Element, SiteParser, parsers_for};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::LazyLock;

use encoding_rs::Encoding;
use html5ever::interface::{
    Attribute, ElemName, ElementFlags, NodeOrText, QualName, QuirksMode, TreeSink,
};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::{LocalName, Namespace, ParseOpts, parse_document};
use regex::Regex;
use url::Url;

pub const MAX_ADDRESS: usize = 500;
const CELL_LIMIT: usize = 1000;

const DROPPED_TAGS: &[&str] = &[
    "script", "style", "noscript", "svg", "canvas", "iframe", "object", "head", "nav", "footer",
    "aside", "button", "select", "textarea",
];

const DROPPED_ROLES: &[&str] = &[
    "navigation",
    "banner",
    "contentinfo",
    "complementary",
    "search",
    "dialog",
];

const BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "blockquote",
    "details",
    "div",
    "dl",
    "dd",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "form",
    "header",
    "hr",
    "main",
    "ol",
    "p",
    "section",
    "summary",
    "table",
    "td",
    "th",
    "ul",
];

static WS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").expect("valid whitespace regex"));
static BLANK_LINES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").expect("valid blank lines regex"));
static STREAMED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\$(RC|RS)\("([^"]+)","([^"]+)"\)"#).expect("valid React streaming regex")
});

#[derive(Debug, Clone)]
pub struct Dom {
    pub nodes: Vec<DomNode>,
    pub document: usize,
}

#[derive(Debug, Clone)]
pub struct DomNode {
    pub kind: NodeKind,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
}

#[derive(Debug, Clone)]
pub enum NodeKind {
    Document,
    Element {
        name: QualName,
        attrs: Vec<(String, String)>,
        template_contents: Option<usize>,
        mathml_integration: bool,
    },
    Text(String),
    Comment(String),
    Other,
}

impl Dom {
    pub fn parse(html: &str) -> Self {
        let sink = ArenaSink::new();
        parse_document(sink, ParseOpts::default())
            .from_utf8()
            .one(html.as_bytes())
    }

    pub fn elem_tag(&self, id: usize) -> Option<&str> {
        match &self.nodes[id].kind {
            NodeKind::Element { name, .. } => Some(name.local.as_ref()),
            _ => None,
        }
    }

    pub fn attr(&self, id: usize, name: &str) -> Option<&str> {
        match &self.nodes[id].kind {
            NodeKind::Element { attrs, .. } => attrs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str()),
            _ => None,
        }
    }

    pub fn has_attr(&self, id: usize, name: &str) -> bool {
        self.attr(id, name).is_some()
    }

    pub fn template_contents(&self, id: usize) -> Option<usize> {
        match &self.nodes[id].kind {
            NodeKind::Element {
                template_contents, ..
            } => *template_contents,
            _ => None,
        }
    }

    /// Logical children of a node (for `<template>`, includes its `template_contents`
    /// fragment children as well as any direct children).
    pub fn logical_children(&self, id: usize) -> Vec<usize> {
        let mut out = Vec::new();
        if let Some(frag) = self.template_contents(id) {
            out.extend_from_slice(&self.nodes[frag].children);
        }
        out.extend_from_slice(&self.nodes[id].children);
        out
    }

    pub fn text_content(&self, id: usize) -> String {
        let mut out = String::new();
        self.collect_text(id, &mut out);
        out
    }

    fn collect_text(&self, id: usize, out: &mut String) {
        match &self.nodes[id].kind {
            NodeKind::Text(t) => out.push_str(t),
            NodeKind::Element {
                template_contents, ..
            } => {
                if let Some(frag) = *template_contents {
                    for &c in &self.nodes[frag].children {
                        self.collect_text(c, out);
                    }
                }
                for &c in &self.nodes[id].children {
                    self.collect_text(c, out);
                }
            }
            NodeKind::Document => {
                for &c in &self.nodes[id].children {
                    self.collect_text(c, out);
                }
            }
            NodeKind::Comment(_) | NodeKind::Other => {}
        }
    }

    pub fn iter_preorder(&self, root: usize) -> Vec<usize> {
        let mut order = Vec::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            order.push(id);
            let mut kids = self.logical_children(id);
            kids.reverse();
            stack.extend(kids);
        }
        order
    }

    fn detach(&mut self, id: usize) {
        if let Some(parent) = self.nodes[id].parent.take() {
            self.nodes[parent].children.retain(|&c| c != id);
        }
    }

    fn insert_before(&mut self, anchor: usize, node: usize) {
        let Some(parent) = self.nodes[anchor].parent else {
            return;
        };
        if node == anchor || self.is_ancestor(node, parent) {
            return;
        }
        self.detach(node);
        self.nodes[node].parent = Some(parent);
        if let Some(pos) = self.nodes[parent]
            .children
            .iter()
            .position(|&c| c == anchor)
        {
            self.nodes[parent].children.insert(pos, node);
        } else {
            self.nodes[parent].children.push(node);
        }
    }

    fn is_ancestor(&self, candidate: usize, mut node: usize) -> bool {
        while let Some(parent) = self.nodes[node].parent {
            if parent == candidate {
                return true;
            }
            node = parent;
        }
        candidate == node
    }

    fn move_children_before(&mut self, source: usize, anchor: usize) {
        let children = self.logical_children(source);
        for child in children {
            self.insert_before(anchor, child);
        }
        self.detach(source);
    }
}

struct ArenaElemName {
    name: QualName,
}

impl std::fmt::Debug for ArenaElemName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.name.fmt(f)
    }
}

impl ElemName for ArenaElemName {
    fn ns(&self) -> &Namespace {
        &self.name.ns
    }

    fn local_name(&self) -> &LocalName {
        &self.name.local
    }
}

struct ArenaSink {
    nodes: RefCell<Vec<DomNode>>,
}

impl ArenaSink {
    fn new() -> Self {
        Self {
            nodes: RefCell::new(vec![DomNode {
                kind: NodeKind::Document,
                parent: None,
                children: Vec::new(),
            }]),
        }
    }

    fn push_node(&self, kind: NodeKind) -> usize {
        let mut nodes = self.nodes.borrow_mut();
        let id = nodes.len();
        nodes.push(DomNode {
            kind,
            parent: None,
            children: Vec::new(),
        });
        id
    }

    fn detach_mut(nodes: &mut [DomNode], id: usize) {
        if let Some(parent) = nodes[id].parent.take() {
            nodes[parent].children.retain(|&c| c != id);
        }
    }
}

impl TreeSink for ArenaSink {
    type Handle = usize;
    type Output = Dom;
    type ElemName<'a>
        = ArenaElemName
    where
        Self: 'a;

    fn finish(self) -> Self::Output {
        Dom {
            nodes: self.nodes.into_inner(),
            document: 0,
        }
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> Self::Handle {
        0
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> Self::ElemName<'a> {
        let nodes = self.nodes.borrow();
        match &nodes[*target].kind {
            NodeKind::Element { name, .. } => ArenaElemName { name: name.clone() },
            _ => unreachable!("elem_name called on non-element node"),
        }
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<Attribute>,
        flags: ElementFlags,
    ) -> Self::Handle {
        let template_contents = if flags.template {
            Some(self.push_node(NodeKind::Document))
        } else {
            None
        };
        let attrs = attrs
            .into_iter()
            .map(|a| (a.name.local.to_string(), a.value.to_string()))
            .collect();
        self.push_node(NodeKind::Element {
            name,
            attrs,
            template_contents,
            mathml_integration: flags.mathml_annotation_xml_integration_point,
        })
    }

    fn create_comment(&self, text: StrTendril) -> Self::Handle {
        self.push_node(NodeKind::Comment(text.to_string()))
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> Self::Handle {
        self.push_node(NodeKind::Other)
    }

    fn append(&self, parent: &Self::Handle, child: NodeOrText<Self::Handle>) {
        let mut nodes = self.nodes.borrow_mut();
        match child {
            NodeOrText::AppendText(text) => {
                if let Some(&last) = nodes[*parent].children.last()
                    && let NodeKind::Text(existing) = &mut nodes[last].kind
                {
                    existing.push_str(&text);
                    return;
                }
                let id = nodes.len();
                nodes.push(DomNode {
                    kind: NodeKind::Text(text.to_string()),
                    parent: Some(*parent),
                    children: Vec::new(),
                });
                nodes[*parent].children.push(id);
            }
            NodeOrText::AppendNode(id) => {
                Self::detach_mut(&mut nodes, id);
                nodes[id].parent = Some(*parent);
                nodes[*parent].children.push(id);
            }
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        let has_parent = self.nodes.borrow()[*element].parent.is_some();
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
    }

    fn get_template_contents(&self, target: &Self::Handle) -> Self::Handle {
        let nodes = self.nodes.borrow();
        match &nodes[*target].kind {
            NodeKind::Element {
                template_contents: Some(frag),
                ..
            } => *frag,
            _ => unreachable!("get_template_contents called on non-template node"),
        }
    }

    fn same_node(&self, x: &Self::Handle, y: &Self::Handle) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &Self::Handle, new_node: NodeOrText<Self::Handle>) {
        let mut nodes = self.nodes.borrow_mut();
        let Some(parent) = nodes[*sibling].parent else {
            return;
        };
        let Some(pos) = nodes[parent].children.iter().position(|&c| c == *sibling) else {
            return;
        };
        match new_node {
            NodeOrText::AppendText(text) => {
                if pos > 0 {
                    let prev = nodes[parent].children[pos - 1];
                    if let NodeKind::Text(existing) = &mut nodes[prev].kind {
                        existing.push_str(&text);
                        return;
                    }
                }
                let id = nodes.len();
                nodes.push(DomNode {
                    kind: NodeKind::Text(text.to_string()),
                    parent: Some(parent),
                    children: Vec::new(),
                });
                nodes[parent].children.insert(pos, id);
            }
            NodeOrText::AppendNode(id) => {
                Self::detach_mut(&mut nodes, id);
                let pos = nodes[parent]
                    .children
                    .iter()
                    .position(|&c| c == *sibling)
                    .unwrap_or(nodes[parent].children.len());
                nodes[id].parent = Some(parent);
                nodes[parent].children.insert(pos, id);
            }
        }
    }

    fn add_attrs_if_missing(&self, target: &Self::Handle, attrs: Vec<Attribute>) {
        let mut nodes = self.nodes.borrow_mut();
        if let NodeKind::Element {
            attrs: existing, ..
        } = &mut nodes[*target].kind
        {
            for attr in attrs {
                let name = attr.name.local.to_string();
                if !existing.iter().any(|(k, _)| k.eq_ignore_ascii_case(&name)) {
                    existing.push((name, attr.value.to_string()));
                }
            }
        }
    }

    fn remove_from_parent(&self, target: &Self::Handle) {
        let mut nodes = self.nodes.borrow_mut();
        Self::detach_mut(&mut nodes, *target);
    }

    fn reparent_children(&self, node: &Self::Handle, new_parent: &Self::Handle) {
        let mut nodes = self.nodes.borrow_mut();
        let children = std::mem::take(&mut nodes[*node].children);
        for child in children {
            nodes[child].parent = Some(*new_parent);
            nodes[*new_parent].children.push(child);
        }
    }

    fn is_mathml_annotation_xml_integration_point(&self, handle: &Self::Handle) -> bool {
        let nodes = self.nodes.borrow();
        matches!(
            &nodes[*handle].kind,
            NodeKind::Element {
                mathml_integration: true,
                ..
            }
        )
    }
}

pub fn inline_ws(text: &str) -> Cow<'_, str> {
    WS_RE.replace_all(text, " ")
}

/// Decodes response bytes using an optional declared charset, falling back to
/// UTF-8 (tolerating a truncated multi-byte character at the end of a capped
/// buffer) and finally Windows-1252 / HTML `<meta charset>`.
pub fn decode_body(body: &[u8], declared_charset: Option<&str>) -> String {
    if let Some(label) = declared_charset
        && let Some(encoding) = Encoding::for_label(label.trim().as_bytes())
    {
        let (cow, _, _) = encoding.decode(body);
        return cow.into_owned();
    }

    if is_valid_utf8_prefix(body) {
        return String::from_utf8_lossy(body).into_owned();
    }

    if let Some(encoding) = sniff_meta_charset(body) {
        let (cow, _, _) = encoding.decode(body);
        return cow.into_owned();
    }

    let (cow, _, _) = encoding_rs::WINDOWS_1252.decode(body);
    cow.into_owned()
}

/// Checks whether `bytes` is valid UTF-8, allowing an incomplete multi-byte
/// sequence at the very end (which happens when responses are truncated at `MAX_BYTES`).
fn is_valid_utf8_prefix(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        Err(err) => err.error_len().is_none(),
    }
}

fn sniff_meta_charset(body: &[u8]) -> Option<&'static Encoding> {
    let head_len = body.len().min(4096);
    let head = String::from_utf8_lossy(&body[..head_len]);
    static META_CHARSET_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)charset\s*=\s*["']?([a-z0-9._-]+)"#).expect("valid meta charset regex")
    });
    META_CHARSET_RE
        .captures(&head)
        .and_then(|caps| caps.get(1))
        .and_then(|m| Encoding::for_label(m.as_str().as_bytes()))
}

pub fn extract_charset(content_type: Option<&str>) -> Option<String> {
    let header = content_type?;
    for part in header.split(';').skip(1) {
        let part = part.trim();
        if let Some((key, val)) = part.split_once('=')
            && key.trim().eq_ignore_ascii_case("charset")
        {
            let cleaned = val.trim().trim_matches('"').trim_matches('\'').trim();
            if !cleaned.is_empty() {
                return Some(cleaned.to_string());
            }
        }
    }
    None
}

/// Converts an HTML document into `(title, markdown)` using the same structural
/// rules as `Belluxx/sharp-search`'s `fetch.py`.
pub fn page_text(body: &[u8], base_url: &str, declared_charset: Option<&str>) -> (String, String) {
    let html = decode_body(body, declared_charset);
    let mut dom = Dom::parse(&html);
    let base = Url::parse(base_url).ok();

    let title = find_first_tag(&dom, dom.document, "title")
        .map(|id| inline_ws(&dom.text_content(id)).trim().to_string())
        .unwrap_or_default();

    place_streamed(&mut dom);

    let sites = parsers_for(base.as_ref());
    let full_text = text_of(&dom, &[dom.document], base.as_ref(), &sites);

    let mains = find_all_tags(&dom, dom.document, "main");
    let candidates = if mains.is_empty() {
        find_all_tags(&dom, dom.document, "article")
    } else {
        mains
    };

    let text = if candidates.len() == 1 {
        let main_text = text_of(&dom, &candidates, base.as_ref(), &sites);
        if main_text.chars().count() * 2 > full_text.chars().count() {
            main_text
        } else {
            full_text
        }
    } else {
        full_text
    };

    (title, text)
}

/// Counts external/page links (`<a href="...">`) excluding empty, fragment,
/// `javascript:`, `mailto:`, and `tel:` links.
pub fn count_links(body: &[u8]) -> usize {
    let html = decode_body(body, None);
    let dom = Dom::parse(&html);
    let mut count = 0;
    for id in dom.iter_preorder(dom.document) {
        if dom.elem_tag(id) == Some("a")
            && let Some(href) = dom.attr(id, "href")
        {
            let trimmed = href.trim().to_ascii_lowercase();
            if !trimmed.is_empty()
                && !trimmed.starts_with('#')
                && !trimmed.starts_with("javascript:")
                && !trimmed.starts_with("mailto:")
                && !trimmed.starts_with("tel:")
            {
                count += 1;
            }
        }
    }
    count
}

fn find_first_tag(dom: &Dom, root: usize, tag: &str) -> Option<usize> {
    dom.iter_preorder(root)
        .into_iter()
        .find(|&id| dom.elem_tag(id) == Some(tag))
}

fn find_all_tags(dom: &Dom, root: usize, tag: &str) -> Vec<usize> {
    dom.iter_preorder(root)
        .into_iter()
        .filter(|&id| dom.elem_tag(id) == Some(tag))
        .collect()
}

/// Applies React streaming SSR `$RC(boundary, content)` and
/// `$RS(segment, placeholder)` directives in place on the parsed DOM.
fn place_streamed(dom: &mut Dom) {
    let all_nodes = dom.iter_preorder(dom.document);
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut script_texts: Vec<String> = Vec::new();

    for id in all_nodes {
        if let Some(attr_id) = dom.attr(id, "id")
            && !attr_id.is_empty()
        {
            by_id.insert(attr_id.to_string(), id);
        }
        if dom.elem_tag(id) == Some("script") {
            script_texts.push(dom.text_content(id));
        }
    }

    for text in script_texts {
        for caps in STREAMED_RE.captures_iter(&text) {
            let call = &caps[1];
            let first = &caps[2];
            let second = &caps[3];
            let (moved_key, there_key) = if call == "RS" {
                (first, second)
            } else {
                (second, first)
            };
            let (Some(&moved), Some(&there)) = (by_id.get(moved_key), by_id.get(there_key)) else {
                continue;
            };
            if dom.nodes[moved].parent.is_none() || dom.nodes[there].parent.is_none() {
                continue;
            }

            if call == "RS" {
                dom.move_children_before(moved, there);
                dom.detach(there);
                continue;
            }

            // $RC: remove loading fallback siblings from `there` up to matching `<!--/$-->`.
            let Some(parent) = dom.nodes[there].parent else {
                continue;
            };
            let siblings = dom.nodes[parent].children.clone();
            let Some(start_idx) = siblings.iter().position(|&c| c == there) else {
                continue;
            };
            let mut loading = vec![there];
            let mut depth: i32 = 0;
            let mut end_node = None;

            for &sib in &siblings[start_idx + 1..] {
                if let NodeKind::Comment(comment) = &dom.nodes[sib].kind {
                    if comment == "/$" && depth == 0 {
                        end_node = Some(sib);
                        break;
                    }
                    depth += match comment.as_str() {
                        "$" | "$?" | "$!" => 1,
                        "/$" => -1,
                        _ => 0,
                    };
                }
                loading.push(sib);
            }

            if let Some(end) = end_node {
                for node in loading {
                    dom.detach(node);
                }
                dom.move_children_before(moved, end);
            }
        }
    }
}

fn text_of(dom: &Dom, roots: &[usize], base: Option<&Url>, sites: &[&dyn SiteParser]) -> String {
    let mut out = Vec::new();
    for &root in roots {
        render(dom, root, base, sites, &mut out);
    }
    let joined = out.concat();
    let mut lines = Vec::new();
    let mut in_code = false;
    for line in joined.split('\n') {
        if line.trim() == "```" {
            in_code = !in_code;
            lines.push("```");
        } else if in_code {
            lines.push(line.trim_end());
        } else {
            lines.push(line.trim());
        }
    }
    let collapsed = lines.join("\n");
    BLANK_LINES_RE
        .replace_all(&collapsed, "\n\n")
        .trim()
        .to_string()
}

fn render(
    dom: &Dom,
    id: usize,
    base: Option<&Url>,
    sites: &[&dyn SiteParser],
    out: &mut Vec<String>,
) {
    match &dom.nodes[id].kind {
        NodeKind::Document => {
            for &child in &dom.nodes[id].children {
                render(dom, child, base, sites, out);
            }
        }
        NodeKind::Text(text) => {
            out.push(inline_ws(text).into_owned());
        }
        NodeKind::Comment(_) | NodeKind::Other => {}
        NodeKind::Element { .. } => {
            let Some(tag) = dom.elem_tag(id) else {
                return;
            };
            let element = Element::new(dom, id);
            if let Some(markdown) = sites.iter().find_map(|site| site.render_element(&element)) {
                out.push(markdown);
                return;
            }
            if DROPPED_TAGS.contains(&tag)
                || dom
                    .attr(id, "role")
                    .is_some_and(|r| DROPPED_ROLES.contains(&r))
                || dom.has_attr(id, "hidden")
                || dom.attr(id, "aria-hidden") == Some("true")
            {
                return;
            }

            let children = dom.logical_children(id);

            // Streamed pages put content in <template>, while text-only <template> holds data (e.g. JSON settings).
            if tag == "template" {
                let has_element_child = children
                    .iter()
                    .any(|&c| matches!(dom.nodes[c].kind, NodeKind::Element { .. }));
                if !has_element_child {
                    return;
                }
            }

            if tag == "pre" {
                let raw = dom.text_content(id);
                let trimmed = raw.trim_matches('\n');
                out.push(format!("\n\n```\n{trimmed}\n```\n\n"));
                return;
            }

            if tag == "tr"
                && let Some(row) = table_row_cells(dom, id, base, sites)
            {
                if row.iter().any(|c| !c.is_empty()) {
                    out.push(format!("\n| {}", row.join(" | ")));
                }
                return;
            }

            let heading_level = heading_level(tag);
            let is_block = BLOCK_TAGS.contains(&tag);

            if tag == "br" {
                out.push("\n".to_string());
            } else if is_block {
                out.push("\n\n".to_string());
            } else if let Some(level) = heading_level {
                out.push(format!("\n\n{} ", "#".repeat(level)));
            } else if tag == "li" {
                out.push("\n- ".to_string());
            }

            let start = out.len();
            for child in children {
                render(dom, child, base, sites, out);
            }

            if tag == "a"
                && let Some(base_url) = base
            {
                let href_raw = dom.attr(id, "href").unwrap_or("");
                if let Ok(resolved) = base_url.join(href_raw) {
                    let href = resolved.as_str();
                    let label = out[start..].concat();
                    let label = label.trim();
                    let same_page = defrag(href) == defrag(base_url.as_str());
                    if !label.is_empty()
                        && matches!(resolved.scheme(), "http" | "https")
                        && !same_page
                        && href.len() <= MAX_ADDRESS
                    {
                        let link_target = shorten_same_origin(base_url, &resolved);
                        out.truncate(start);
                        out.push(format!("[{label}]({link_target})"));
                    }
                }
            }

            if is_block || heading_level.is_some() {
                out.push("\n\n".to_string());
            }
        }
    }
}

fn heading_level(tag: &str) -> Option<usize> {
    match tag {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    }
}

fn defrag(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

fn shorten_same_origin(base: &Url, target: &Url) -> String {
    let href = target.as_str();
    if let Ok(root) = base.join("/") {
        let prefix = root.as_str().trim_end_matches('/');
        if let Some(path) = href.strip_prefix(prefix)
            && !path.is_empty()
            && base
                .join(path)
                .ok()
                .is_some_and(|rejoined| rejoined.as_str() == href)
        {
            return path.to_string();
        }
    }
    href.to_string()
}

fn table_row_cells(
    dom: &Dom,
    row_id: usize,
    base: Option<&Url>,
    sites: &[&dyn SiteParser],
) -> Option<Vec<String>> {
    let subtree = dom.iter_preorder(row_id);
    let mut cells = Vec::new();
    for id in subtree {
        if id == row_id {
            continue;
        }
        match dom.elem_tag(id) {
            Some("pre") | Some("table") => return None,
            Some("td") | Some("th") => cells.push(id),
            _ => {}
        }
    }
    if cells.is_empty() {
        return None;
    }
    for &cell in &cells {
        if inline_ws(&dom.text_content(cell)).chars().count() > CELL_LIMIT {
            return None;
        }
    }
    Some(
        cells
            .into_iter()
            .map(|cell| inline_ws(&text_of(dom, &[cell], base, sites)).into_owned())
            .collect(),
    )
}
