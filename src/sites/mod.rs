//! Site-specific parsers that refine the general HTML-to-Markdown conversion.
//!
//! The general converter in [`crate::markdown`] only keeps text and `<a href>` links. Some
//! sites put essential content in attributes or custom elements instead (for example, Reddit
//! stores video URLs on `<shreddit-player>`). A [`SiteParser`] matches page URLs and may
//! render individual elements itself; any element it declines falls back to the general rules.
//!
//! To add a site, create `src/sites/<site>.rs` implementing [`SiteParser`] and register it in
//! [`PARSERS`].

mod reddit;

use url::Url;

use crate::markdown::Dom;

pub use reddit::Reddit;

/// Parsers consulted for every converted page, in order.
pub static PARSERS: &[&dyn SiteParser] = &[&Reddit];

/// A per-site extension to the general HTML-to-Markdown conversion.
pub trait SiteParser: Sync {
    /// Short identifier used in diagnostics and tests.
    fn name(&self) -> &'static str;

    /// Whether this parser applies to a page at `url`.
    fn matches(&self, url: &Url) -> bool;

    /// Markdown that replaces `element` and its whole subtree, or `None` to let the general
    /// converter (and later parsers) handle it. Called before the general rules, so a parser
    /// can also render elements the general converter drops.
    fn render_element(&self, element: &Element<'_>) -> Option<String>;
}

/// Returns the registered parsers that apply to `url`.
pub fn parsers_for(url: Option<&Url>) -> Vec<&'static dyn SiteParser> {
    let Some(url) = url else {
        return Vec::new();
    };
    PARSERS
        .iter()
        .copied()
        .filter(|parser| parser.matches(url))
        .collect()
}

/// Whether `url`'s host is `domain` or one of its subdomains.
pub fn host_is(url: &Url, domain: &str) -> bool {
    url.host_str().is_some_and(|host| {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        host == domain
            || host
                .strip_suffix(domain)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

/// Read-only view of one parsed element, handed to [`SiteParser::render_element`].
pub struct Element<'a> {
    dom: &'a Dom,
    id: usize,
}

impl<'a> Element<'a> {
    pub(crate) fn new(dom: &'a Dom, id: usize) -> Self {
        Self { dom, id }
    }

    /// Lowercase local tag name.
    pub fn tag(&self) -> &'a str {
        self.dom.elem_tag(self.id).unwrap_or_default()
    }

    /// Entity-decoded attribute value, matched case-insensitively.
    pub fn attr(&self, name: &str) -> Option<&'a str> {
        self.dom.attr(self.id, name)
    }
}
