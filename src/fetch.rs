use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use http::header::{CONTENT_TYPE, HeaderMap, HeaderValue, LOCATION, USER_AGENT};
use http::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use wreq::cookie::Jar;
use wreq::{Client, redirect};
use wreq_util::Emulation;

use crate::challenge::{ChallengeConfig, run_scripts, validate_navigation};
use crate::markdown::{count_links, decode_body, extract_charset, page_text};
use crate::net::{
    HostResolver, IpPolicy, NetError, PinnedResolver, PublicIpPolicy, SystemHostResolver,
    parse_http_url, resolve_and_check,
};

pub const MAX_BYTES: usize = 2 << 20;
pub const MAX_REDIRECTS: usize = 5;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
pub const CHALLENGE_ROUNDS: usize = 2;
pub const SPARSE_CHARS: usize = 1000;
pub const SPARSE_LINKS: usize = 10;
pub const DEFAULT_PAGE_CHARACTERS: usize = 40_000;

const REFUSAL_STATUSES: &[u16] = &[202, 401, 403, 405, 429];
const BOT_CHECK_MARKERS: &[&[u8]] = &[b"id=\"anubis_version\"", b"id=\"sec-if-cpt-container\""];

pub const DEFAULT_FALLBACK_AGENTS: &[&str] = &[
    "Slackbot-LinkExpanding 1.0 (+https://api.slack.com/robots)",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_11_1) AppleWebKit/601.2.4 (KHTML, like Gecko) Version/9.0.1 Safari/601.2.4 facebookexternalhit/1.1 Facebot Twitterbot/1.0",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchedPage {
    pub url: String,
    pub title: String,
    /// Markdown for HTML pages, or the decoded body for any other content type.
    pub text: String,
    /// Decoded HTML of the final page the Markdown was converted from; `None` for non-HTML responses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageChunk {
    pub url: String,
    pub title: String,
    pub text: String,
    pub offset: usize,
    pub total_chars: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

#[derive(Debug, Error)]
pub enum FetchError {
    #[error("{0}")]
    Net(#[from] NetError),
    #[error("could not load the page: {0}")]
    Load(String),
    #[error("could not load the page: HTTP {0}")]
    HttpStatus(u16),
    #[error("could not load the page: blocked by a bot check")]
    BotCheck,
    #[error("could not load the page: too many redirects")]
    TooManyRedirects,
    #[error("could not load the page: timed out")]
    TimedOut,
    #[error("not a text page: {0}")]
    NotText(String),
}

impl FetchError {
    fn is_blocked(&self) -> bool {
        match self {
            FetchError::BotCheck => true,
            FetchError::HttpStatus(code) => REFUSAL_STATUSES.contains(code),
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FetchOptions {
    pub fallbacks: bool,
    pub timeout: Duration,
    pub fallback_agents: Vec<String>,
    pub challenge: ChallengeConfig,
    pub max_bytes: usize,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            fallbacks: true,
            timeout: DEFAULT_TIMEOUT,
            fallback_agents: DEFAULT_FALLBACK_AGENTS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            challenge: ChallengeConfig::default(),
            max_bytes: MAX_BYTES,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Fetcher {
    pub options: FetchOptions,
    pub resolver: Arc<dyn HostResolver>,
    pub ip_policy: Arc<dyn IpPolicy>,
}

impl Default for Fetcher {
    fn default() -> Self {
        Self {
            options: FetchOptions::default(),
            resolver: Arc::new(SystemHostResolver),
            ip_policy: Arc::new(PublicIpPolicy),
        }
    }
}

impl Fetcher {
    pub fn with_options(options: FetchOptions) -> Self {
        Self {
            options,
            ..Default::default()
        }
    }

    pub async fn fetch(&self, address: &str) -> Result<FetchedPage, FetchError> {
        let deadline = Instant::now() + self.options.timeout;
        let mut primary_page: Option<FetchedPage> = None;
        let mut refusal: Option<FetchError> = None;

        match self.fetch_session(address, deadline, None).await {
            Ok((page, sparse)) => {
                if !(self.options.fallbacks && sparse) {
                    return Ok(page);
                }
                primary_page = Some(page);
            }
            Err(err) if self.options.fallbacks && err.is_blocked() => {
                refusal = Some(err);
            }
            Err(err) => return Err(err),
        }

        for agent in &self.options.fallback_agents {
            if Instant::now() >= deadline {
                break;
            }
            match self
                .fetch_session(address, deadline, Some(agent.as_str()))
                .await
            {
                Ok((other, _)) => {
                    let prev_len = primary_page.as_ref().map_or(0, |p| p.text.chars().count());
                    if other.text.chars().count() > prev_len {
                        return Ok(other);
                    }
                }
                Err(_) => continue,
            }
        }

        if let Some(page) = primary_page {
            Ok(page)
        } else {
            Err(refusal.unwrap_or(FetchError::BotCheck))
        }
    }

    async fn fetch_session(
        &self,
        address: &str,
        deadline: Instant,
        fallback_agent: Option<&str>,
    ) -> Result<(FetchedPage, bool), FetchError> {
        let jar = Arc::new(Jar::default());
        let mut req = StepRequest {
            method: Method::GET,
            url: address.trim().to_string(),
            body: None,
            content_type: None,
        };
        let mut shown: Option<String> = None;
        let mut last_url = req.url.clone();
        let mut last_title = String::new();
        let mut last_text = String::new();
        let mut last_body = Vec::new();
        let mut last_charset: Option<String> = None;
        let mut scripted = false;

        for round in 0..=CHALLENGE_ROUNDS {
            let loaded = self
                .load_with_redirects(&jar, deadline, req, fallback_agent)
                .await?;
            last_url = loaded.url.clone();
            if !matches!(
                loaded.content_type.as_str(),
                "text/html" | "application/xhtml+xml"
            ) || loaded.body.iter().all(|b| b.is_ascii_whitespace())
            {
                let text = decode_body(&loaded.body, loaded.charset.as_deref());
                return Ok((
                    FetchedPage {
                        url: shown.unwrap_or(loaded.url),
                        title: String::new(),
                        text,
                        html: None,
                    },
                    false,
                ));
            }

            let (title, text) = page_text(&loaded.body, &loaded.url, loaded.charset.as_deref());
            scripted = contains_ascii_case_insensitive(&loaded.body, b"<script");
            last_title = title;
            last_text = text;
            last_body = loaded.body;
            last_charset = loaded.charset.clone();

            if !last_text.is_empty() || round == CHALLENGE_ROUNDS || !scripted {
                break;
            }

            let html = decode_body(&last_body, loaded.charset.as_deref());
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(FetchError::TimedOut);
            }
            let mut challenge_cfg = self.options.challenge;
            if remaining < challenge_cfg.timeout {
                challenge_cfg.timeout = remaining;
            }
            let challenge_url = last_url.clone();
            let nav = tokio::task::spawn_blocking(move || {
                run_scripts(&challenge_url, &html, challenge_cfg)
            })
            .await
            .ok()
            .flatten();

            let Some(validated) = nav.and_then(|n| validate_navigation(&last_url, n)) else {
                break;
            };

            let cookie_uri = last_url.clone();
            for (name, value) in validated.cookies {
                jar.add(format!("{name}={value}; Path=/"), cookie_uri.as_str());
            }

            let method = Method::from_bytes(validated.method.as_bytes()).unwrap_or(Method::GET);
            shown.get_or_insert_with(|| last_url.clone());
            req = StepRequest {
                method,
                url: validated.url,
                body: validated.body,
                content_type: validated.content_type,
            };
        }

        let sparse = scripted
            && last_text.chars().count() < SPARSE_CHARS
            && count_links(&last_body) < SPARSE_LINKS;
        let html = decode_body(&last_body, last_charset.as_deref());

        Ok((
            FetchedPage {
                url: shown.unwrap_or(last_url),
                title: last_title,
                text: last_text,
                html: Some(html),
            },
            sparse,
        ))
    }

    async fn load_with_redirects(
        &self,
        jar: &Arc<Jar>,
        deadline: Instant,
        mut req: StepRequest,
        fallback_agent: Option<&str>,
    ) -> Result<LoadedResponse, FetchError> {
        for _ in 0..=MAX_REDIRECTS {
            let (url, host, pinned_addr) =
                resolve_and_check(&req.url, self.resolver.as_ref(), self.ip_policy.as_ref())
                    .await?;

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(FetchError::TimedOut);
            }

            let client = build_client(jar.clone(), host, pinned_addr, remaining, fallback_agent)?;
            let mut builder = client.request(req.method.clone(), url.as_str());
            if let Some(ref ct) = req.content_type
                && let Ok(val) = HeaderValue::from_str(ct)
            {
                builder = builder.header(CONTENT_TYPE, val);
            }
            if let Some(ref body) = req.body {
                builder = builder.body(body.clone());
            }

            let response = tokio::time::timeout(remaining, builder.send())
                .await
                .map_err(|_| FetchError::TimedOut)?
                .map_err(map_wreq_error)?;

            let status = response.status();
            if is_redirect(status)
                && let Some(loc_val) = response.headers().get(LOCATION)
                && let Ok(loc_str) = loc_val.to_str()
                && !loc_str.is_empty()
            {
                let next_url = url
                    .join(loc_str)
                    .map_err(|_| FetchError::Load(format!("invalid redirect target: {loc_str}")))?;
                req.url = next_url.to_string();
                if status == StatusCode::SEE_OTHER
                    || (req.method == Method::POST
                        && matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND))
                {
                    req.method = Method::GET;
                    req.body = None;
                    req.content_type = None;
                }
                continue;
            }

            self.check_blocked_status(status.as_u16())?;
            if status.as_u16() >= 400 {
                return Err(FetchError::HttpStatus(status.as_u16()));
            }

            let content_type_header = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            let kind = content_type_header
                .as_deref()
                .unwrap_or("text/html")
                .split(';')
                .next()
                .unwrap_or("text/html")
                .trim()
                .to_ascii_lowercase();

            if !(kind.starts_with("text/")
                || kind.ends_with("json")
                || kind.ends_with("xml")
                || kind.ends_with("javascript"))
            {
                return Err(FetchError::NotText(kind));
            }

            let charset = extract_charset(content_type_header.as_deref());
            let mut body = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk_res) = {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(FetchError::TimedOut);
                }
                tokio::time::timeout(rem, stream.next())
                    .await
                    .map_err(|_| FetchError::TimedOut)?
            } {
                let chunk = chunk_res.map_err(map_wreq_error)?;
                let space = self.options.max_bytes.saturating_sub(body.len());
                if space == 0 {
                    break;
                }
                if chunk.len() >= space {
                    body.extend_from_slice(&chunk[..space]);
                    break;
                }
                body.extend_from_slice(&chunk);
            }

            self.check_blocked_body(&body)?;
            return Ok(LoadedResponse {
                url: url.to_string(),
                content_type: kind,
                charset,
                body,
            });
        }

        Err(FetchError::TooManyRedirects)
    }

    fn check_blocked_status(&self, status: u16) -> Result<(), FetchError> {
        if self.options.fallbacks && REFUSAL_STATUSES.contains(&status) {
            return Err(FetchError::HttpStatus(status));
        }
        Ok(())
    }

    fn check_blocked_body(&self, body: &[u8]) -> Result<(), FetchError> {
        if self.options.fallbacks
            && BOT_CHECK_MARKERS
                .iter()
                .any(|marker| contains_bytes(body, marker))
        {
            return Err(FetchError::BotCheck);
        }
        Ok(())
    }
}

struct StepRequest {
    method: Method,
    url: String,
    body: Option<String>,
    content_type: Option<String>,
}

struct LoadedResponse {
    url: String,
    content_type: String,
    charset: Option<String>,
    body: Vec<u8>,
}

fn build_client(
    jar: Arc<Jar>,
    host: String,
    addr: std::net::SocketAddr,
    timeout: Duration,
    fallback_agent: Option<&str>,
) -> Result<Client, FetchError> {
    let mut builder = Client::builder()
        .redirect(redirect::Policy::none())
        .cookie_provider(jar)
        .dns_resolver(PinnedResolver::new(host, addr))
        .timeout(timeout);

    if let Some(ua) = fallback_agent {
        let mut headers = HeaderMap::new();
        if let Ok(val) = HeaderValue::from_str(ua) {
            headers.insert(USER_AGENT, val);
        }
        builder = builder.default_headers(headers);
    } else {
        builder = builder.emulation(Emulation::Safari26_4);
    }

    builder
        .build()
        .map_err(|err| FetchError::Load(err.to_string()))
}

fn is_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

fn map_wreq_error(err: wreq::Error) -> FetchError {
    if err.is_timeout() {
        FetchError::TimedOut
    } else {
        FetchError::Load(err.to_string())
    }
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn contains_ascii_case_insensitive(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    haystack
        .windows(needle_lower.len())
        .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

/// Slices a fetched page by Unicode character offset and builds structured chunk metadata.
pub fn chunk_page(page: &FetchedPage, offset: usize, max_chars: usize) -> PageChunk {
    let chars: Vec<char> = page.text.chars().collect();
    let total = chars.len();
    let start = offset.min(total);
    let end = if max_chars == 0 {
        total
    } else {
        total.min(start.saturating_add(max_chars))
    };
    let slice: String = chars[start..end].iter().collect();
    let next_offset = if end < total { Some(end) } else { None };
    PageChunk {
        url: page.url.clone(),
        title: page.title.clone(),
        text: slice,
        offset: start,
        total_chars: total,
        next_offset,
    }
}

/// Renders a `PageChunk` identically to `Belluxx/sharp-search`'s `page_part`.
pub fn format_page_chunk(chunk: &PageChunk) -> String {
    let mut part = if chunk.text.is_empty() {
        if chunk.offset > 0 {
            "(offset is past the end of the page)".to_string()
        } else {
            "(the page has no text)".to_string()
        }
    } else {
        chunk.text.clone()
    };

    if chunk.offset == 0 {
        let header = if chunk.title.is_empty() {
            format!("{}\n\n", chunk.url)
        } else {
            format!("# {}\n{}\n\n", chunk.title, chunk.url)
        };
        part = format!("{header}{part}");
    }

    if let Some(end) = chunk.next_offset {
        part.push_str(&format!(
            "\n\n[Characters {}-{} of {}. Use offset={} to continue]",
            chunk.offset, end, chunk.total_chars, end
        ));
    }

    part
}

pub fn normalize_url(input: &str) -> Result<String, FetchError> {
    parse_http_url(input)?;
    Ok(input.trim().to_string())
}
