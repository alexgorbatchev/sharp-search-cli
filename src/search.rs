use std::collections::HashMap;
use std::time::Duration;

use futures_util::future::join_all;
use http::header::{ACCEPT, ACCEPT_LANGUAGE, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::{Url, form_urlencoded};
use wreq::{Client, redirect};
use wreq_util::Emulation;

use crate::markdown::{Dom, inline_ws};

pub const DEFAULT_LIMIT: usize = 8;
pub const MAX_LIMIT: usize = 20;
pub const MAX_SNIPPET: usize = 500;
pub const DEFAULT_SEARCH_TIMEOUT: Duration = Duration::from_secs(20);

pub const DEFAULT_ENGINES: &[SearchEngine] = &[
    SearchEngine::DuckDuckGo,
    SearchEngine::Yahoo,
    SearchEngine::Mojeek,
    SearchEngine::Wikipedia,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchEngine {
    DuckDuckGo,
    Yahoo,
    Mojeek,
    Wikipedia,
}

impl SearchEngine {
    pub fn as_str(self) -> &'static str {
        match self {
            SearchEngine::DuckDuckGo => "duckduckgo",
            SearchEngine::Yahoo => "yahoo",
            SearchEngine::Mojeek => "mojeek",
            SearchEngine::Wikipedia => "wikipedia",
        }
    }

    pub fn parse(value: &str) -> Result<Self, SearchError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "duckduckgo" | "ddg" => Ok(SearchEngine::DuckDuckGo),
            "yahoo" => Ok(SearchEngine::Yahoo),
            "mojeek" => Ok(SearchEngine::Mojeek),
            "wikipedia" | "wiki" => Ok(SearchEngine::Wikipedia),
            other => Err(SearchError::UnknownEngine(other.to_string())),
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            SearchEngine::DuckDuckGo => "https://html.duckduckgo.com",
            SearchEngine::Yahoo => "https://search.yahoo.com",
            SearchEngine::Mojeek => "https://www.mojeek.com",
            SearchEngine::Wikipedia => "https://en.wikipedia.org",
        }
    }
}

#[derive(Debug, Error)]
pub enum SearchError {
    #[error("The query is empty")]
    EmptyQuery,
    #[error("\"!!\" shortcuts are not supported. Remove \"!!\" from the query")]
    BangShortcut,
    #[error("the search engine failed: HTTP {0}")]
    EngineHttp(u16),
    #[error("the search engine is not responding")]
    Unreachable,
    #[error("the search engine returned an invalid response")]
    InvalidResponse,
    #[error("unknown search engine: {0} (supported: duckduckgo, yahoo, mojeek, wikipedia)")]
    UnknownEngine(String),
    #[error("invalid SearXNG URL: {0}")]
    InvalidSearxngUrl(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResultItem {
    pub title: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub engines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Infobox {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResponse {
    pub query: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub infoboxes: Vec<Infobox>,
    pub results: Vec<SearchResultItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresponsive_engines: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct SearchConfig {
    pub searxng_url: Option<String>,
    pub engines: Vec<SearchEngine>,
    pub timeout: Duration,
    pub engine_base_urls: HashMap<SearchEngine, String>,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            searxng_url: None,
            engines: DEFAULT_ENGINES.to_vec(),
            timeout: DEFAULT_SEARCH_TIMEOUT,
            engine_base_urls: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Searcher {
    pub config: SearchConfig,
}

impl Searcher {
    pub fn with_config(config: SearchConfig) -> Self {
        Self { config }
    }

    pub async fn search(
        &self,
        raw_query: &str,
        limit: usize,
    ) -> Result<SearchResponse, SearchError> {
        let query = raw_query.trim();
        if query.is_empty() {
            return Err(SearchError::EmptyQuery);
        }
        let limit = limit.clamp(1, MAX_LIMIT);

        if let Some(ref searxng_base) = self.config.searxng_url {
            let body = self.query_searxng(searxng_base, query).await?;
            return parse_searxng_response(query, &body, limit);
        }

        if contains_bang_shortcut(query) {
            return Err(SearchError::BangShortcut);
        }

        let engines = if self.config.engines.is_empty() {
            DEFAULT_ENGINES.to_vec()
        } else {
            self.config.engines.clone()
        };

        let client = build_search_client(self.config.timeout)?;
        let futures = engines.into_iter().map(|engine| {
            let client = client.clone();
            let base = self
                .config
                .engine_base_urls
                .get(&engine)
                .map(String::as_str)
                .unwrap_or_else(|| engine.default_base_url())
                .to_string();
            let q = query.to_string();
            async move {
                let res = query_builtin_engine(&client, engine, &base, &q).await;
                (engine, res)
            }
        });

        let outcomes = join_all(futures).await;
        Ok(merge_engine_outcomes(query, outcomes, limit))
    }

    async fn query_searxng(&self, base_url: &str, query: &str) -> Result<Vec<u8>, SearchError> {
        let search_url = build_searxng_url(base_url, query)?;
        let client = Client::builder()
            .redirect(redirect::Policy::none())
            .timeout(self.config.timeout)
            .build()
            .map_err(|_| SearchError::Unreachable)?;

        let response = client
            .get(search_url)
            .send()
            .await
            .map_err(|_| SearchError::Unreachable)?;

        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            return Err(SearchError::BangShortcut);
        }
        if status >= 400 {
            return Err(SearchError::EngineHttp(status));
        }

        response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|_| SearchError::Unreachable)
    }
}

pub fn build_searxng_url(base_url: &str, query: &str) -> Result<String, SearchError> {
    let parsed = Url::parse(base_url.trim())
        .map_err(|_| SearchError::InvalidSearxngUrl(base_url.to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") || !parsed.has_host() {
        return Err(SearchError::InvalidSearxngUrl(base_url.to_string()));
    }
    let base_trimmed = base_url.trim().trim_end_matches('/');
    let encoded: String = form_urlencoded::Serializer::new(String::new())
        .append_pair("q", query)
        .append_pair("format", "json")
        .finish();
    Ok(format!("{base_trimmed}/search?{encoded}"))
}

fn contains_bang_shortcut(query: &str) -> bool {
    query.split_whitespace().any(|tok| tok.starts_with("!!"))
}

fn build_search_client(timeout: Duration) -> Result<Client, SearchError> {
    let mut headers = HeaderMap::new();
    headers.insert(
        ACCEPT,
        HeaderValue::from_static(
            "text/html,application/xhtml+xml,application/xml;q=0.9,application/json;q=0.8,*/*;q=0.7",
        ),
    );
    headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));

    Client::builder()
        .emulation(Emulation::Safari26_4)
        .default_headers(headers)
        .redirect(redirect::Policy::limited(3))
        .timeout(timeout)
        .build()
        .map_err(|_| SearchError::Unreachable)
}

async fn query_builtin_engine(
    client: &Client,
    engine: SearchEngine,
    base_url: &str,
    query: &str,
) -> Result<Vec<SearchResultItem>, String> {
    let base = base_url.trim_end_matches('/');
    let url = match engine {
        SearchEngine::DuckDuckGo => {
            let qs: String = form_urlencoded::Serializer::new(String::new())
                .append_pair("q", query)
                .finish();
            format!("{base}/html/?{qs}")
        }
        SearchEngine::Yahoo => {
            let qs: String = form_urlencoded::Serializer::new(String::new())
                .append_pair("p", query)
                .finish();
            format!("{base}/search?{qs}")
        }
        SearchEngine::Mojeek => {
            let qs: String = form_urlencoded::Serializer::new(String::new())
                .append_pair("q", query)
                .finish();
            format!("{base}/search?{qs}")
        }
        SearchEngine::Wikipedia => {
            let qs: String = form_urlencoded::Serializer::new(String::new())
                .append_pair("action", "opensearch")
                .append_pair("format", "json")
                .append_pair("limit", "5")
                .append_pair("search", query)
                .finish();
            format!("{base}/w/api.php?{qs}")
        }
    };

    let response = client.get(&url).send().await.map_err(|err| {
        if err.is_timeout() {
            "timeout".to_string()
        } else {
            "connection failed".to_string()
        }
    })?;

    let status = response.status().as_u16();
    if status >= 400 {
        return Err(format!("HTTP {status}"));
    }

    let body = response
        .text()
        .await
        .map_err(|_| "read failed".to_string())?;

    let items = match engine {
        SearchEngine::DuckDuckGo => parse_duckduckgo_html(&body),
        SearchEngine::Yahoo => parse_yahoo_html(&body),
        SearchEngine::Mojeek => parse_mojeek_html(&body),
        SearchEngine::Wikipedia => parse_wikipedia_opensearch(&body)?,
    };

    Ok(items)
}

fn merge_engine_outcomes(
    query: &str,
    outcomes: Vec<(SearchEngine, Result<Vec<SearchResultItem>, String>)>,
    limit: usize,
) -> SearchResponse {
    let mut unresponsive = Vec::new();
    let mut entries: Vec<RankedEntry> = Vec::new();
    let mut index_by_key: HashMap<String, usize> = HashMap::new();

    for (engine, outcome) in outcomes {
        match outcome {
            Ok(items) => {
                for (rank, item) in items.into_iter().enumerate() {
                    let Some(key) = canonical_url_key(&item.url) else {
                        continue;
                    };
                    let score = 1.0 / (60.0 + (rank as f64) + 1.0);
                    let engine_name = engine.as_str().to_string();
                    if let Some(&idx) = index_by_key.get(&key) {
                        let entry = &mut entries[idx];
                        entry.score += score;
                        if entry.item.title.is_empty() && !item.title.is_empty() {
                            entry.item.title = item.title;
                        }
                        if item.snippet.chars().count() > entry.item.snippet.chars().count() {
                            entry.item.snippet = item.snippet;
                        }
                        if !entry.item.engines.contains(&engine_name) {
                            entry.item.engines.push(engine_name);
                        }
                    } else {
                        let idx = entries.len();
                        index_by_key.insert(key, idx);
                        entries.push(RankedEntry {
                            score,
                            order: idx,
                            item: SearchResultItem {
                                title: clean_snippet(&item.title),
                                url: item.url,
                                snippet: clean_snippet(&item.snippet),
                                engines: vec![engine_name],
                            },
                        });
                    }
                }
            }
            Err(reason) => {
                unresponsive.push((engine.as_str().to_string(), reason));
            }
        }
    }

    entries.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.order.cmp(&b.order))
    });

    let results = entries
        .into_iter()
        .take(limit)
        .map(|entry| entry.item)
        .collect();

    SearchResponse {
        query: query.to_string(),
        answers: Vec::new(),
        infoboxes: Vec::new(),
        results,
        unresponsive_engines: unresponsive,
    }
}

struct RankedEntry {
    score: f64,
    order: usize,
    item: SearchResultItem,
}

fn canonical_url_key(raw: &str) -> Option<String> {
    let mut parsed = Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || !parsed.has_host() {
        return None;
    }
    parsed.set_fragment(None);
    let mut s = parsed.to_string();
    if s.ends_with('/') && parsed.path() != "/" {
        s.pop();
    }
    Some(s)
}

pub fn clean_snippet(text: &str) -> String {
    let collapsed = inline_ws(text);
    let trimmed = collapsed.trim();
    let count = trimmed.chars().count();
    if count > MAX_SNIPPET {
        let prefix: String = trimmed.chars().take(MAX_SNIPPET).collect();
        format!("{prefix}…")
    } else {
        trimmed.to_string()
    }
}

/// Parses a SearXNG JSON payload identically to `Belluxx/sharp-search`'s `search_text`.
pub fn parse_searxng_response(
    query: &str,
    body: &[u8],
    limit: usize,
) -> Result<SearchResponse, SearchError> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| SearchError::InvalidResponse)?;
    let obj = value.as_object().ok_or(SearchError::InvalidResponse)?;
    let raw_results = obj
        .get("results")
        .and_then(|v| v.as_array())
        .ok_or(SearchError::InvalidResponse)?;

    let mut answers = Vec::new();
    if let Some(arr) = obj.get("answers").and_then(|v| v.as_array()) {
        for item in arr {
            let raw = match item {
                serde_json::Value::String(s) => Some(s.as_str()),
                serde_json::Value::Object(map) => map.get("answer").and_then(|v| v.as_str()),
                _ => None,
            };
            if let Some(s) = raw {
                let cleaned = clean_snippet(s);
                if !cleaned.is_empty() {
                    answers.push(cleaned);
                }
            }
        }
    }

    let mut infoboxes = Vec::new();
    if let Some(arr) = obj.get("infoboxes").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(map) = item.as_object()
                && let Some(content) = map.get("content").and_then(|v| v.as_str())
            {
                let content = clean_snippet(content);
                if !content.is_empty() {
                    let title = map
                        .get("infobox")
                        .and_then(|v| v.as_str())
                        .map(clean_snippet)
                        .unwrap_or_default();
                    infoboxes.push(Infobox { title, content });
                }
            }
        }
    }

    let limit = limit.clamp(1, MAX_LIMIT);
    let mut results = Vec::new();
    for item in raw_results {
        if results.len() >= limit {
            break;
        }
        let Some(map) = item.as_object() else {
            continue;
        };
        let Some(url) = map.get("url").and_then(|v| v.as_str()) else {
            continue;
        };
        if url.is_empty() {
            continue;
        }
        let title = map
            .get("title")
            .and_then(|v| v.as_str())
            .map(clean_snippet)
            .unwrap_or_default();
        let snippet = map
            .get("content")
            .and_then(|v| v.as_str())
            .map(clean_snippet)
            .unwrap_or_default();
        let engines = map
            .get("engines")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| e.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        results.push(SearchResultItem {
            title,
            url: url.to_string(),
            snippet,
            engines,
        });
    }

    let mut unresponsive = Vec::new();
    if let Some(arr) = obj.get("unresponsive_engines").and_then(|v| v.as_array()) {
        for pair in arr {
            if let Some(parts) = pair.as_array()
                && !parts.is_empty()
            {
                let name = value_to_plain(&parts[0]);
                let reason = parts.get(1).map(value_to_plain).unwrap_or_default();
                unresponsive.push((name, reason));
            }
        }
    }

    Ok(SearchResponse {
        query: query.to_string(),
        answers,
        infoboxes,
        results,
        unresponsive_engines: unresponsive,
    })
}

fn value_to_plain(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Renders a `SearchResponse` identically to `Belluxx/sharp-search`'s `search_text`.
pub fn format_search_text(resp: &SearchResponse) -> String {
    let mut blocks = Vec::new();

    for answer in &resp.answers {
        if !answer.is_empty() {
            blocks.push(answer.clone());
        }
    }

    for box_item in &resp.infoboxes {
        if !box_item.content.is_empty() {
            if box_item.title.is_empty() {
                blocks.push(box_item.content.clone());
            } else {
                blocks.push(format!("{}: {}", box_item.title, box_item.content));
            }
        }
    }

    for (idx, item) in resp.results.iter().enumerate() {
        let rank = idx + 1;
        let heading = if item.title.is_empty() {
            item.url.as_str()
        } else {
            item.title.as_str()
        };
        let mut lines = vec![format!("{rank}. {heading}"), format!("   {}", item.url)];
        if !item.snippet.is_empty() {
            lines.push(format!("   {}", item.snippet));
        }
        blocks.push(lines.join("\n"));
    }

    if !blocks.is_empty() {
        return blocks.join("\n\n");
    }

    if resp.unresponsive_engines.is_empty() {
        "No results found".to_string()
    } else {
        let silent: Vec<String> = resp
            .unresponsive_engines
            .iter()
            .map(|(engine, reason)| {
                if reason.is_empty() {
                    engine.clone()
                } else {
                    format!("{engine}: {reason}")
                }
            })
            .collect();
        format!(
            "No results found. Engines that failed: {}",
            silent.join("; ")
        )
    }
}

/// Compact, zero-padding agent-mode formatting for CLI output (`AGENT=1`).
pub fn format_search_agent(resp: &SearchResponse) -> String {
    let mut lines = Vec::new();
    for answer in &resp.answers {
        if !answer.is_empty() {
            lines.push(format!("answer: {answer}"));
        }
    }
    for box_item in &resp.infoboxes {
        if !box_item.content.is_empty() {
            if box_item.title.is_empty() {
                lines.push(format!("infobox: {}", box_item.content));
            } else {
                lines.push(format!("infobox: {}: {}", box_item.title, box_item.content));
            }
        }
    }
    for (idx, item) in resp.results.iter().enumerate() {
        let rank = idx + 1;
        let title = if item.title.is_empty() {
            item.url.as_str()
        } else {
            item.title.as_str()
        };
        if item.snippet.is_empty() {
            lines.push(format!("{rank}\t{title}\t{}", item.url));
        } else {
            lines.push(format!("{rank}\t{title}\t{}\t{}", item.url, item.snippet));
        }
    }
    if !lines.is_empty() {
        return lines.join("\n");
    }
    format_search_text(resp)
}

fn has_class(dom: &Dom, id: usize, class_name: &str) -> bool {
    dom.attr(id, "class")
        .is_some_and(|classes| classes.split_whitespace().any(|c| c == class_name))
}

pub fn parse_duckduckgo_html(html: &str) -> Vec<SearchResultItem> {
    let dom = Dom::parse(html);
    let mut results = Vec::new();

    for id in dom.iter_preorder(dom.document) {
        if !has_class(&dom, id, "result") || has_class(&dom, id, "result--ad") {
            continue;
        }
        let mut title = String::new();
        let mut href = String::new();
        let mut snippet = String::new();

        for child in dom.iter_preorder(id) {
            if href.is_empty()
                && dom.elem_tag(child) == Some("a")
                && has_class(&dom, child, "result__a")
            {
                if let Some(raw_href) = dom.attr(child, "href") {
                    href = unwrap_duckduckgo_url(raw_href);
                }
                title = clean_snippet(&dom.text_content(child));
            } else if snippet.is_empty() && has_class(&dom, child, "result__snippet") {
                snippet = clean_snippet(&dom.text_content(child));
            }
        }

        if !href.is_empty() && !href.contains("duckduckgo.com/y.js") {
            results.push(SearchResultItem {
                title,
                url: href,
                snippet,
                engines: vec!["duckduckgo".to_string()],
            });
        }
    }

    results
}

pub fn unwrap_duckduckgo_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let normalized = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else if trimmed.starts_with('/') {
        format!("https://duckduckgo.com{trimmed}")
    } else {
        trimmed.to_string()
    };

    if let Ok(parsed) = Url::parse(&normalized) {
        if parsed.path().starts_with("/l/") {
            for (k, v) in parsed.query_pairs() {
                if k == "uddg" && (v.starts_with("http://") || v.starts_with("https://")) {
                    return v.into_owned();
                }
            }
        }
        if matches!(parsed.scheme(), "http" | "https") {
            return parsed.to_string();
        }
    }
    String::new()
}

pub fn parse_yahoo_html(html: &str) -> Vec<SearchResultItem> {
    let dom = Dom::parse(html);
    let mut results = Vec::new();

    for id in dom.iter_preorder(dom.document) {
        if !has_class(&dom, id, "algo") {
            continue;
        }
        let mut title = String::new();
        let mut href = String::new();
        let mut snippet = String::new();

        for child in dom.iter_preorder(id) {
            if href.is_empty() && dom.elem_tag(child) == Some("a") {
                let candidate = dom.attr(child, "href").unwrap_or("");
                let unwrapped = unwrap_yahoo_url(candidate);
                if !unwrapped.is_empty() {
                    let link_text = clean_snippet(&dom.text_content(child));
                    if !link_text.is_empty() {
                        href = unwrapped;
                        title = link_text;
                    }
                }
            } else if snippet.is_empty()
                && (has_class(&dom, child, "compText") || dom.elem_tag(child) == Some("p"))
            {
                let text = clean_snippet(&dom.text_content(child));
                if !text.is_empty() && text != title {
                    snippet = text;
                }
            }
        }

        if !href.is_empty() {
            results.push(SearchResultItem {
                title,
                url: href,
                snippet,
                engines: vec!["yahoo".to_string()],
            });
        }
    }

    results
}

pub fn unwrap_yahoo_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(ru_idx) = trimmed.find("/RU=") {
        let rest = &trimmed[ru_idx + 4..];
        let encoded = rest.split("/RK=").next().unwrap_or(rest);
        if let Ok(decoded) = percent_encoding::percent_decode_str(encoded).decode_utf8()
            && (decoded.starts_with("http://") || decoded.starts_with("https://"))
        {
            return decoded.into_owned();
        }
    }
    if let Ok(parsed) = Url::parse(trimmed)
        && matches!(parsed.scheme(), "http" | "https")
        && !parsed
            .host_str()
            .is_some_and(|h| h.ends_with(".search.yahoo.com"))
    {
        return parsed.to_string();
    }
    String::new()
}

pub fn parse_mojeek_html(html: &str) -> Vec<SearchResultItem> {
    let dom = Dom::parse(html);
    let mut results = Vec::new();

    for id in dom.iter_preorder(dom.document) {
        if dom.elem_tag(id) != Some("ul") || !has_class(&dom, id, "results-standard") {
            continue;
        }
        for &li in &dom.nodes[id].children {
            if dom.elem_tag(li) != Some("li") {
                continue;
            }
            let mut title = String::new();
            let mut href = String::new();
            let mut snippet = String::new();
            for child in dom.iter_preorder(li) {
                if href.is_empty()
                    && dom.elem_tag(child) == Some("a")
                    && has_class(&dom, child, "title")
                    && let Some(raw_href) = dom.attr(child, "href")
                    && (raw_href.starts_with("http://") || raw_href.starts_with("https://"))
                {
                    href = raw_href.trim().to_string();
                    title = clean_snippet(&dom.text_content(child));
                } else if snippet.is_empty()
                    && dom.elem_tag(child) == Some("p")
                    && has_class(&dom, child, "s")
                {
                    snippet = clean_snippet(&dom.text_content(child));
                }
            }
            if !href.is_empty() {
                results.push(SearchResultItem {
                    title,
                    url: href,
                    snippet,
                    engines: vec!["mojeek".to_string()],
                });
            }
        }
    }

    results
}

pub fn parse_wikipedia_opensearch(body: &str) -> Result<Vec<SearchResultItem>, String> {
    let parsed: serde_json::Value =
        serde_json::from_str(body).map_err(|_| "invalid JSON".to_string())?;
    let arr = parsed
        .as_array()
        .ok_or_else(|| "invalid opensearch response".to_string())?;
    if arr.len() < 4 {
        return Err("incomplete opensearch response".to_string());
    }
    let titles = arr[1]
        .as_array()
        .ok_or_else(|| "invalid titles".to_string())?;
    let descriptions = arr[2]
        .as_array()
        .ok_or_else(|| "invalid descriptions".to_string())?;
    let urls = arr[3]
        .as_array()
        .ok_or_else(|| "invalid urls".to_string())?;

    let mut results = Vec::new();
    for ((title, desc), url) in titles.iter().zip(descriptions.iter()).zip(urls.iter()) {
        if let Some(url_str) = url.as_str()
            && !url_str.is_empty()
        {
            results.push(SearchResultItem {
                title: title.as_str().map(clean_snippet).unwrap_or_default(),
                url: url_str.to_string(),
                snippet: desc.as_str().map(clean_snippet).unwrap_or_default(),
                engines: vec!["wikipedia".to_string()],
            });
        }
    }
    Ok(results)
}
