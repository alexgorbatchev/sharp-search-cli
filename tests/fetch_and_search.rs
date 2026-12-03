use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, COOKIE, LOCATION, USER_AGENT};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::stream;
use sharp_search_cli::fetch::{
    FetchOptions, Fetcher, chunk_page, format_page_chunk, normalize_url,
};
use sharp_search_cli::net::{HostResolver, IpPolicy, ResolveFuture};
use sharp_search_cli::search::{
    SearchConfig, SearchEngine, Searcher, build_searxng_url, clean_snippet, format_search_agent,
    format_search_text, parse_duckduckgo_html, parse_mojeek_html, parse_searxng_response,
    parse_wikipedia_opensearch, parse_yahoo_html, unwrap_duckduckgo_url, unwrap_yahoo_url,
};

const BOT_CHECK: &str = r#"<form method="GET" action="/checked"><input type="hidden" name="solution"></form><script>document.cookie = "passed=1";document.addEventListener("DOMContentLoaded", async () => { const form = document.forms[0]; form.elements.namedItem("solution").value = await (async (e) => e + e)("ab"); form.requestSubmit() })</script>"#;

#[derive(Debug)]
struct OnlyLoopbackOne;

impl IpPolicy for OnlyLoopbackOne {
    fn is_allowed(&self, ip: IpAddr) -> bool {
        ip == IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))
    }
}

#[derive(Debug)]
struct SiteTestResolver;

impl HostResolver for SiteTestResolver {
    fn resolve_host(&self, host: &str, _port: u16) -> ResolveFuture {
        let matched = host == "site.test";
        Box::pin(async move {
            if matched {
                Ok(vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))])
            } else {
                Ok(vec![])
            }
        })
    }
}

async fn spawn_mock_site() -> (String, u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let away_target = format!("http://127.0.0.2:{port}/page");

    let app = Router::new()
        .route("/page", get(|| async { html_resp(200, "<title>Arrived</title><p>Arrived</p>") }))
        .route("/hop", get(|| async { redirect_resp(302, "/page") }))
        .route("/loop", get(|| async { redirect_resp(302, "/loop") }))
        .route(
            "/away",
            get(move || {
                let target = away_target.clone();
                async move { redirect_resp(302, &target) }
            }),
        )
        .route("/post-hop", post(|| async { redirect_resp(302, "/page") }))
        .route(
            "/post-challenge",
            get(|| async {
                html_resp(
                    200,
                    r#"<form method="POST" action="/post-hop"><input type="hidden" name="k" value="v"></form><script>document.forms[0].submit()</script>"#,
                )
            }),
        )
        .route(
            "/checked",
            get(|headers: HeaderMap, uri: Uri| async move {
                let q = parse_query(&uri);
                let cookie = headers
                    .get(COOKIE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let passed = q.get("solution").map(String::as_str) == Some("abab")
                    && cookie.contains("passed=1");
                html_resp(200, if passed { "<p>Welcome</p>" } else { BOT_CHECK })
            }),
        )
        .route(
            "/shell",
            get(|headers: HeaderMap| async move {
                let ua = user_agent(&headers);
                if ua.starts_with("Slackbot") {
                    html_resp(200, "<p>Welcome to the page</p>")
                } else {
                    let body = format!(
                        "<nav>{}</nav><p>Loading...</p><script></script>",
                        r#"<a href="/page">Page</a>"#.repeat(10)
                    );
                    html_resp(200, &body)
                }
            }),
        )
        .route(
            "/splash",
            get(|headers: HeaderMap| async move {
                let ua = user_agent(&headers);
                if ua.starts_with("Slackbot") {
                    html_resp(200, "<p>Welcome to the page</p>")
                } else {
                    html_resp(200, "<p>Checking</p><script></script>")
                }
            }),
        )
        .route(
            "/anubis",
            get(|headers: HeaderMap| async move {
                let ua = user_agent(&headers);
                if ua.contains("Mozilla") {
                    html_resp(
                        200,
                        r#"<script id="anubis_version">"v1"</script><p>Making sure you're not a bot!</p>"#,
                    )
                } else {
                    html_resp(200, "<p>Welcome</p>")
                }
            }),
        )
        .route(
            "/previews",
            get(|headers: HeaderMap| async move {
                let ua = user_agent(&headers);
                if ua.starts_with("Slackbot") {
                    html_resp(200, "<p>Welcome</p>")
                } else {
                    html_resp(403, "<p>Forbidden</p>")
                }
            }),
        )
        .route(
            "/refused",
            get(|headers: HeaderMap| async move {
                let ua = user_agent(&headers);
                if ua.contains("Safari") {
                    html_resp(403, "")
                } else {
                    html_resp(200, "")
                }
            }),
        )
        .route(
            "/picture",
            get(|| async {
                let mut resp = (StatusCode::OK, b"\x89PNG".as_slice()).into_response();
                resp.headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("image/png"));
                resp
            }),
        )
        .route(
            "/plain",
            get(|| async {
                let mut resp = (StatusCode::OK, "plain text body").into_response();
                resp.headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
                resp
            }),
        )
        .route(
            "/drip",
            get(|| async {
                let s = stream::unfold(0usize, |n| async move {
                    if n >= 50 {
                        return None;
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    Some((Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"<p>Drop</p>")), n + 1))
                });
                let mut resp = Response::new(Body::from_stream(s));
                resp.headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("text/html"));
                resp
            }),
        )
        .route(
            "/big",
            get(|| async {
                let payload = format!("<p>{}</p>", "a".repeat(2048));
                html_resp(200, &payload)
            }),
        )
        // Mock SearXNG + built-in search engine endpoints
        .route(
            "/searx-redirect/search",
            get(|| async { redirect_resp(302, "/page") }),
        )
        .route(
            "/searx-500/search",
            get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
        )
        .route(
            "/searx/search",
            get(|uri: Uri| async move {
                let q = parse_query(&uri);
                let query = q.get("q").cloned().unwrap_or_default();
                let payload = serde_json::json!({
                    "answers": ["42"],
                    "infoboxes": [{"infobox": "Topic", "content": format!("Info for {query}")}],
                    "results": [
                        {"title": "Result One", "url": "https://one.example", "content": "Snippet one"},
                        {"title": "Result Two", "url": "https://two.example", "content": "Snippet two"}
                    ]
                });
                let mut resp = (StatusCode::OK, payload.to_string()).into_response();
                resp.headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                resp
            }),
        )
        .route(
            "/ddg/html/",
            get(|| async {
                html_resp(
                    200,
                    r#"<div class="result"><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fshared.example%2Fguide">Shared Guide</a><a class="result__snippet">Short snippet</a></div>
                       <div class="result result--ad"><a class="result__a" href="https://duckduckgo.com/y.js?ad=1">Ad</a></div>
                       <div class="result"><a class="result__a" href="https://ddg-only.example/doc">DDG Doc</a><div class="result__snippet">Only on DDG</div></div>"#,
                )
            }),
        )
        .route(
            "/yahoo/search",
            get(|| async {
                html_resp(
                    200,
                    r#"<div class="dd algo"><a href="https://r.search.yahoo.com/_ylt=1/RU=https%3A%2F%2Fshared.example%2Fguide/RK=2/RS=x">Shared Guide Yahoo</a><div class="compText"><p>Much longer shared snippet from Yahoo search engine</p></div></div>"#,
                )
            }),
        )
        .route(
            "/mojeek/search",
            get(|| async { (StatusCode::TOO_MANY_REQUESTS, "rate limited") }),
        )
        .route(
            "/wiki/w/api.php",
            get(|| async {
                let mut resp = (
                    StatusCode::OK,
                    r#"["rust",["Rust (programming language)"],["Systems language"],["https://en.wikipedia.org/wiki/Rust"]]"#,
                )
                    .into_response();
                resp.headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                resp
            }),
        );

    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (format!("http://127.0.0.1:{port}"), port, handle)
}

fn parse_query(uri: &Uri) -> HashMap<String, String> {
    url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .into_owned()
        .collect()
}

fn user_agent(headers: &HeaderMap) -> &str {
    headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

fn html_resp(status: u16, body: &str) -> Response {
    let mut resp = (StatusCode::from_u16(status).unwrap(), body.to_string()).into_response();
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp
}

fn redirect_resp(status: u16, location: &str) -> Response {
    let mut resp = StatusCode::from_u16(status).unwrap().into_response();
    resp.headers_mut()
        .insert(LOCATION, HeaderValue::from_str(location).unwrap());
    resp
}

fn test_fetcher(options: FetchOptions) -> Fetcher {
    Fetcher {
        options,
        resolver: Arc::new(SiteTestResolver),
        ip_policy: Arc::new(OnlyLoopbackOne),
    }
}

#[tokio::test]
async fn fetch_end_to_end_offline_suite() {
    let (base, port, handle) = spawn_mock_site().await;
    let fetcher = test_fetcher(FetchOptions::default());

    // Normal page
    let page = fetcher.fetch(&format!("{base}/page")).await.unwrap();
    assert_eq!(page.title, "Arrived");
    assert_eq!(page.text, "Arrived");
    assert_eq!(page.url, format!("{base}/page"));
    let html = page
        .html
        .as_deref()
        .expect("HTML pages keep their raw HTML");
    assert!(html.contains("<title>Arrived</title>"), "{html}");

    // Plain text passthrough
    let plain = fetcher.fetch(&format!("{base}/plain")).await.unwrap();
    assert_eq!(plain.title, "");
    assert_eq!(plain.text, "plain text body");
    assert_eq!(plain.html, None);

    // Redirect hop
    let hopped = fetcher.fetch(&format!("{base}/hop")).await.unwrap();
    assert_eq!(hopped.url, format!("{base}/page"));

    // Redirect to non-allowed IP (127.0.0.2)
    let err = fetcher.fetch(&format!("{base}/away")).await.unwrap_err();
    assert!(
        err.to_string()
            .contains("127.0.0.2 is not a public address")
    );

    // Redirect loop
    let err = fetcher.fetch(&format!("{base}/loop")).await.unwrap_err();
    assert!(err.to_string().contains("too many redirects"));

    // DNS pinning via custom resolver (`site.test` -> 127.0.0.1)
    let pinned_page = fetcher
        .fetch(&format!("http://site.test:{port}/page"))
        .await
        .unwrap();
    assert_eq!(pinned_page.text, "Arrived");

    // End-to-end JS bot check (challenge + cookie + query)
    let checked = fetcher.fetch(&format!("{base}/checked")).await.unwrap();
    assert_eq!(checked.text, "Welcome");
    assert_eq!(checked.url, format!("{base}/checked"));

    // Short page with >= 10 links is NOT treated as sparse bot check
    let shell = fetcher.fetch(&format!("{base}/shell")).await.unwrap();
    assert_eq!(shell.text, "Loading...");

    // Sparse page retries as link preview
    let splash = fetcher.fetch(&format!("{base}/splash")).await.unwrap();
    assert_eq!(splash.text, "Welcome to the page");

    // Sparse page with fallbacks disabled or empty agents returns original text
    let no_fb = test_fetcher(FetchOptions {
        fallbacks: false,
        ..FetchOptions::default()
    });
    assert_eq!(
        no_fb.fetch(&format!("{base}/splash")).await.unwrap().text,
        "Checking"
    );
    let no_agents = test_fetcher(FetchOptions {
        fallback_agents: vec![],
        ..FetchOptions::default()
    });
    assert_eq!(
        no_agents
            .fetch(&format!("{base}/splash"))
            .await
            .unwrap()
            .text,
        "Checking"
    );

    // Anubis and 403 retry as link preview
    assert_eq!(
        fetcher.fetch(&format!("{base}/anubis")).await.unwrap().text,
        "Welcome"
    );
    assert_eq!(
        fetcher
            .fetch(&format!("{base}/previews"))
            .await
            .unwrap()
            .text,
        "Welcome"
    );

    // 403 refused when fallbacks yield no text
    let err = fetcher.fetch(&format!("{base}/refused")).await.unwrap_err();
    assert!(err.to_string().contains("HTTP 403"));

    // Anubis with no fallback agents reports bot check
    let err = no_agents
        .fetch(&format!("{base}/anubis"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("blocked by a bot check"));

    // Fallbacks off returns raw Anubis page and 403 for previews
    assert_eq!(
        no_fb.fetch(&format!("{base}/anubis")).await.unwrap().text,
        "Making sure you're not a bot!"
    );
    let err = no_fb.fetch(&format!("{base}/previews")).await.unwrap_err();
    assert!(err.to_string().contains("HTTP 403"));

    // Unreadable: 404 and non-text image/png
    let err = fetcher.fetch(&format!("{base}/missing")).await.unwrap_err();
    assert!(err.to_string().contains("HTTP 404"));
    let err = fetcher.fetch(&format!("{base}/picture")).await.unwrap_err();
    assert!(err.to_string().contains("not a text page: image/png"));

    // Slow streaming page times out cleanly
    let fast_timeout = test_fetcher(FetchOptions {
        timeout: Duration::from_millis(300),
        ..FetchOptions::default()
    });
    let err = fast_timeout
        .fetch(&format!("{base}/drip"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("timed out"), "got: {err}");

    // Byte cap truncates oversized responses cleanly
    let tiny_cap = test_fetcher(FetchOptions {
        max_bytes: 128,
        ..FetchOptions::default()
    });
    let big = tiny_cap.fetch(&format!("{base}/big")).await.unwrap();
    assert!(big.text.len() <= 128);

    // Default Fetcher & Searcher constructors
    let default_fetcher = Fetcher::default();
    assert!(default_fetcher.options.fallbacks);
    let custom_fetcher = Fetcher::with_options(FetchOptions {
        fallbacks: false,
        ..Default::default()
    });
    assert!(!custom_fetcher.options.fallbacks);
    let _default_searcher = Searcher::default();

    // POST -> 302 -> GET method downgrade via JS form submit
    let post_hop = fetcher
        .fetch(&format!("{base}/post-challenge"))
        .await
        .unwrap();
    assert_eq!(post_hop.text, "Arrived");

    // Chunk formatting and URL normalization
    let chunk0 = chunk_page(&page, 0, 3);
    assert_eq!(chunk0.next_offset, Some(3));
    assert!(format_page_chunk(&chunk0).contains("Use offset=3 to continue"));
    let chunk_past = chunk_page(&page, 99, 10);
    assert_eq!(
        format_page_chunk(&chunk_past),
        "(offset is past the end of the page)"
    );
    let empty_page = sharp_search_cli::fetch::FetchedPage {
        url: format!("{base}/empty"),
        title: String::new(),
        text: String::new(),
        html: None,
    };
    let chunk_empty = chunk_page(&empty_page, 0, 100);
    assert!(format_page_chunk(&chunk_empty).contains("(the page has no text)"));
    let chunk_all = chunk_page(&page, 0, 0);
    assert_eq!(chunk_all.next_offset, None);
    assert!(normalize_url("https://example.com").is_ok());
    assert!(normalize_url("ftp://example.com").is_err());
    assert!(normalize_url("  ").is_err());

    handle.abort();
}

#[tokio::test]
async fn search_searxng_and_builtin_metasearch_offline() {
    let (base, _, handle) = spawn_mock_site().await;

    // Query encoding parity with upstream
    assert_eq!(
        build_searxng_url("http://127.0.0.1:8888", "c++ & rust?").unwrap(),
        "http://127.0.0.1:8888/search?q=c%2B%2B+%26+rust%3F&format=json"
    );
    assert!(build_searxng_url("not-a-url", "x").is_err());

    // SearXNG JSON parsing parity with upstream tests
    let sample = serde_json::json!({
        "answers": ["42", {"answer": "forty-two", "url": "https://a.example"}],
        "infoboxes": [{"infobox": "Rust", "content": "A  language\nfor systems."}],
        "results": [
            {"title": " First ", "url": "https://one.example", "content": "One\n  two"},
            {"title": "No address"},
            {"url": "https://three.example"},
            {"title": "Fourth", "url": "https://four.example"}
        ],
        "unresponsive_engines": [["duckduckgo", "CAPTCHA"]]
    });
    let parsed = parse_searxng_response("rust", sample.to_string().as_bytes(), 2).unwrap();
    assert_eq!(
        format_search_text(&parsed),
        "42\n\nforty-two\n\nRust: A language for systems.\n\n1. First\n   https://one.example\n   One two\n\n2. https://three.example\n   https://three.example"
    );
    let agent_out = format_search_agent(&parsed);
    assert!(agent_out.contains("answer: 42"));
    assert!(agent_out.contains("infobox: Rust: A language for systems."));
    assert!(agent_out.contains("1\tFirst\thttps://one.example\tOne two"));

    // Unnamed infobox, empty-reason unresponsive engine, engines array, and numeric reason
    let extra = serde_json::json!({
        "infoboxes": [{"content": "Plain box"}],
        "results": [],
        "unresponsive_engines": [["yahoo"], ["bing", 503]]
    });
    let extra_parsed = parse_searxng_response("x", extra.to_string().as_bytes(), 8).unwrap();
    assert_eq!(format_search_text(&extra_parsed), "Plain box");
    assert_eq!(format_search_agent(&extra_parsed), "infobox: Plain box");
    let only_unresp = serde_json::json!({
        "results": [],
        "unresponsive_engines": [["yahoo"], ["bing", 503]]
    });
    let only_parsed = parse_searxng_response("x", only_unresp.to_string().as_bytes(), 8).unwrap();
    assert_eq!(
        format_search_text(&only_parsed),
        "No results found. Engines that failed: yahoo; bing: 503"
    );

    // Truncated snippet at 500 chars
    let long = "a".repeat(900);
    assert_eq!(clean_snippet(&long), format!("{}…", "a".repeat(500)));

    // Empty results with and without unresponsive engines
    let empty_failed = parse_searxng_response(
        "x",
        br#"{"results":[],"unresponsive_engines":[["duckduckgo","CAPTCHA"],["google","timeout"]]}"#,
        8,
    )
    .unwrap();
    assert_eq!(
        format_search_text(&empty_failed),
        "No results found. Engines that failed: duckduckgo: CAPTCHA; google: timeout"
    );
    let empty_clean = parse_searxng_response("x", br#"{"results":[]}"#, 8).unwrap();
    assert_eq!(format_search_text(&empty_clean), "No results found");
    assert_eq!(format_search_agent(&empty_clean), "No results found");

    // Invalid response
    assert!(parse_searxng_response("x", b"<html>403</html>", 8).is_err());

    // Live local SearXNG HTTP mode: success, redirect rejection, HTTP 500, empty query
    let searx_ok = Searcher::with_config(SearchConfig {
        searxng_url: Some(format!("{base}/searx")),
        ..Default::default()
    });
    let resp = searx_ok.search(" rust ", 1).await.unwrap();
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].title, "Result One");
    assert!(searx_ok.search("   ", 8).await.is_err());

    let searx_redir = Searcher::with_config(SearchConfig {
        searxng_url: Some(format!("{base}/searx-redirect")),
        ..Default::default()
    });
    let err = searx_redir.search("!! rust", 8).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "\"!!\" shortcuts are not supported. Remove \"!!\" from the query"
    );

    let searx_err = Searcher::with_config(SearchConfig {
        searxng_url: Some(format!("{base}/searx-500")),
        ..Default::default()
    });
    let err = searx_err.search("rust", 8).await.unwrap_err();
    assert_eq!(err.to_string(), "the search engine failed: HTTP 500");

    // Built-in pure-Rust metasearch against local engine mocks
    let mut engine_urls = HashMap::new();
    engine_urls.insert(SearchEngine::DuckDuckGo, format!("{base}/ddg"));
    engine_urls.insert(SearchEngine::Yahoo, format!("{base}/yahoo"));
    engine_urls.insert(SearchEngine::Mojeek, format!("{base}/mojeek"));
    engine_urls.insert(SearchEngine::Wikipedia, format!("{base}/wiki"));

    let builtin = Searcher::with_config(SearchConfig {
        searxng_url: None,
        engines: vec![
            SearchEngine::DuckDuckGo,
            SearchEngine::Yahoo,
            SearchEngine::Mojeek,
            SearchEngine::Wikipedia,
        ],
        timeout: Duration::from_secs(5),
        engine_base_urls: engine_urls,
    });
    let merged = builtin.search("rust", 5).await.unwrap();
    // shared.example/guide appears in both DDG and Yahoo, so RRF ranks it #1
    assert_eq!(merged.results[0].url, "https://shared.example/guide");
    assert_eq!(merged.results[0].engines, vec!["duckduckgo", "yahoo"]);
    assert!(merged.results[0].snippet.contains("Yahoo"));
    // Mojeek returned 429 and is recorded as unresponsive
    assert_eq!(
        merged.unresponsive_engines,
        vec![("mojeek".to_string(), "HTTP 429".to_string())]
    );
    // Built-in rejects !! shortcuts too
    assert!(builtin.search("!!w rust", 5).await.is_err());

    // Direct parser, default URLs, unreachable engine, and URL-unwrapping checks
    assert!(
        SearchEngine::DuckDuckGo
            .default_base_url()
            .starts_with("https://")
    );
    assert!(
        SearchEngine::Yahoo
            .default_base_url()
            .starts_with("https://")
    );
    assert!(
        SearchEngine::Mojeek
            .default_base_url()
            .starts_with("https://")
    );
    assert!(
        SearchEngine::Wikipedia
            .default_base_url()
            .starts_with("https://")
    );

    // Unreachable local port exercises built-in connection failure recording
    let mut bad_urls = HashMap::new();
    bad_urls.insert(SearchEngine::DuckDuckGo, "http://127.0.0.1:1".to_string());
    let unreachable_searcher = Searcher::with_config(SearchConfig {
        searxng_url: None,
        engines: vec![SearchEngine::DuckDuckGo],
        timeout: Duration::from_secs(2),
        engine_base_urls: bad_urls,
    });
    let unreach_resp = unreachable_searcher.search("rust", 5).await.unwrap();
    assert!(unreach_resp.results.is_empty());
    assert_eq!(unreach_resp.unresponsive_engines.len(), 1);

    // SearXNG JSON edge cases: engines array, non-object item, empty URL, non-string answer
    let noisy = serde_json::json!({
        "answers": [123, "ok"],
        "infoboxes": [{"infobox": "", "content": "note"}],
        "results": [
            "not-an-object",
            {"title": "Empty", "url": ""},
            {"title": "", "url": "https://notitle.example", "content": "", "engines": ["google"]}
        ]
    });
    let noisy_parsed = parse_searxng_response("q", noisy.to_string().as_bytes(), 8).unwrap();
    assert_eq!(noisy_parsed.results[0].engines, vec!["google"]);
    assert!(
        format_search_agent(&noisy_parsed)
            .contains("1\thttps://notitle.example\thttps://notitle.example")
    );

    assert_eq!(
        unwrap_duckduckgo_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fx"),
        "https://example.com/x"
    );
    assert_eq!(
        unwrap_duckduckgo_url("/l/?uddg=https%3A%2F%2Fexample.com%2Fz"),
        "https://example.com/z"
    );
    assert_eq!(unwrap_duckduckgo_url("not a url"), "");
    assert_eq!(
        unwrap_yahoo_url("https://r.search.yahoo.com/a/RU=https%3A%2F%2Fexample.com%2Fy/RK=2/RS=z"),
        "https://example.com/y"
    );
    assert_eq!(unwrap_yahoo_url("https://r.search.yahoo.com/no-ru"), "");
    assert_eq!(
        unwrap_yahoo_url("https://direct.example/a"),
        "https://direct.example/a"
    );
    let mojeek = parse_mojeek_html(
        r#"<ul class="results-standard"><li><a class="title" href="https://m.example">Mojeek Hit</a><p class="s">Independent index</p></li></ul>"#,
    );
    assert_eq!(mojeek.len(), 1);
    assert_eq!(mojeek[0].title, "Mojeek Hit");
    assert_eq!(
        parse_duckduckgo_html(
            r#"<div class="result"><a class="result__a" href="https://a.example">A</a></div>"#
        )
        .len(),
        1
    );
    assert_eq!(
        parse_yahoo_html(r#"<div class="algo"><a href="https://b.example">B</a><p>Desc</p></div>"#)
            .len(),
        1
    );
    assert_eq!(
        parse_wikipedia_opensearch(
            r#"["q",["Title"],["Desc"],["https://en.wikipedia.org/wiki/T"]]"#
        )
        .unwrap()
        .len(),
        1
    );
    assert!(parse_wikipedia_opensearch("bad").is_err());
    assert!(parse_wikipedia_opensearch("{}").is_err());
    assert!(parse_wikipedia_opensearch("[\"q\"]").is_err());
    assert!(parse_wikipedia_opensearch("[\"q\",1,2,3]").is_err());

    assert_eq!(
        SearchEngine::parse("ddg").unwrap(),
        SearchEngine::DuckDuckGo
    );
    assert_eq!(SearchEngine::parse("yahoo").unwrap(), SearchEngine::Yahoo);
    assert_eq!(SearchEngine::parse("mojeek").unwrap(), SearchEngine::Mojeek);
    assert_eq!(
        SearchEngine::parse("wiki").unwrap(),
        SearchEngine::Wikipedia
    );
    assert!(SearchEngine::parse("unknown").is_err());

    handle.abort();
}
